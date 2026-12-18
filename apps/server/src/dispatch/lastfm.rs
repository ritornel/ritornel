//! The Last.fm calls: status, sign-in and sign-out, the sync, scrobbling
//! and the report. On a server built without Last.fm, `lastfm.status` says
//! so and every other call answers `unsupported` with the reason `not_built`.

use ritornel_contract::{
    KeyParams, LastfmReport, LastfmReportParams, LastfmStatus, LastfmSyncParams, LastfmSyncStarted,
    RpcError, ScrobblingParams, ScrobblingSet, SignInFinishParams, SignInFinished, SignInStarted,
    SignedOut,
};

use super::{Core, Stores};
use crate::lastfm::Lastfm;
use crate::session::Session;

impl Core {
    /// Last.fm, if wired for this run.
    pub(crate) fn lastfm(&self) -> Option<&Lastfm> {
        self.services.lastfm.as_ref()
    }

    /// Wakes the scrobbler: a play that counts may be due.
    pub(crate) fn wake_scrobbler(&self) {
        if let Some(lastfm) = self.lastfm() {
            lastfm.wake();
        }
    }

    /// Only an audible start schedules a send. State snapshots can cancel it.
    #[cfg(feature = "lastfm")]
    pub(super) fn observe_now_playing(
        &self,
        player: ritornel_contract::Id,
        report: &ritornel_contract::LinkPlayerEvent,
    ) {
        use ritornel_contract::{LinkPlayerEvent, PlaybackStatus};
        let Some(lastfm) = self.lastfm() else { return };
        match report {
            LinkPlayerEvent::Began {
                track_id: appearance_id,
                duration_ms,
            } => lastfm.began(player, (*appearance_id).into(), *duration_ms),
            LinkPlayerEvent::Playback(e) if e.state.status != PlaybackStatus::Playing => {
                lastfm.cancel_now_playing(player);
            }
            LinkPlayerEvent::Playback(e) => {
                if let Some(track) = &e.state.track {
                    lastfm.still_playing(player, track.track_id.into());
                }
            }
            _ => {}
        }
    }
}

#[cfg(not(feature = "lastfm"))]
fn not_built() -> RpcError {
    RpcError::not_built("Last.fm")
}

#[cfg(not(feature = "lastfm"))]
impl Core {
    pub(super) fn lastfm_status(&self, _: &Stores) -> Result<LastfmStatus, RpcError> {
        Ok(LastfmStatus {
            available: false,
            configured: false,
            account: None,
            sign_in_again: false,
            scrobbling_since_at_ms: None,
            waiting_for_import_since_at_ms: None,
            deliveries: Vec::new(),
            imported: 0,
            time_zones_set: false,
            import: ritornel_contract::ImportSchedule::default(),
        })
    }

    pub(super) async fn lastfm_sign_in_start_async(
        self: &std::sync::Arc<Self>,
    ) -> Result<SignInStarted, RpcError> {
        Err(not_built())
    }

    pub(super) async fn lastfm_sign_in_finish_async(
        self: &std::sync::Arc<Self>,
        _: &Session,
        _: SignInFinishParams,
    ) -> Result<SignInFinished, RpcError> {
        Err(not_built())
    }

    pub(super) async fn lastfm_sign_out_async(
        self: &std::sync::Arc<Self>,
        _: KeyParams,
    ) -> Result<SignedOut, RpcError> {
        Err(not_built())
    }

    pub(super) fn lastfm_sync(
        &self,
        _: &Stores,
        _: &Session,
        _: &LastfmSyncParams,
        _: bool,
    ) -> Result<LastfmSyncStarted, RpcError> {
        Err(not_built())
    }

    pub(super) async fn lastfm_set_scrobbling_async(
        self: &std::sync::Arc<Self>,
        _: ScrobblingParams,
    ) -> Result<ScrobblingSet, RpcError> {
        Err(not_built())
    }

    pub(super) fn lastfm_report(
        &self,
        _: &Stores,
        _: &LastfmReportParams,
    ) -> Result<LastfmReport, RpcError> {
        Err(not_built())
    }
}

#[cfg(feature = "lastfm")]
mod enabled {
    use ritornel_contract::methods::{
        LastfmSetScrobbling, LastfmSignInFinish, LastfmSignOut, LastfmSync, Method,
    };
    use ritornel_contract::{
        DeliveryCount, DoubtfulTrack, ErrorCode, ErrorReason, ImportSchedule, LastImport,
        NearlyMatched, Receipt, ReceiptStatus,
    };
    use ritornel_engine::{Command, LibraryStore, NewJob, ServiceSession, SettingChange, unsigned};

    use super::*;
    use crate::backup::Backups;
    use crate::dispatch::calls::job_for;
    use crate::dispatch::fingerprint;
    use crate::dispatch::playback::refused;
    use crate::lastfm::{
        Auto, IMPORT_EVERY, IMPORT_ON_OPEN_AFTER, SERVICE, SYNC_JOB, SyncJobParams, Trigger, due,
        keep_session, ms,
    };

    /// The most doubtful tracks one report lists.
    const MAX_DOUBTFUL: u32 = 1000;

    fn not_set_up() -> RpcError {
        RpcError::new(
            ErrorCode::Unavailable,
            "Last.fm is not set up on this server",
        )
    }

    fn not_signed_in() -> RpcError {
        RpcError::new(
            ErrorCode::Unavailable,
            "not signed in to Last.fm: sign in with `ritornelctl lastfm signin`",
        )
        .with_reason(ErrorReason::NotSignedIn)
    }

    fn no_machine_id(error: &ritornel_engine::Error) -> RpcError {
        RpcError::new(ErrorCode::Unavailable, error.to_string())
            .with_reason(ErrorReason::NoMachineId)
    }

    /// Whether the listener has a zone for any date, which a sync needs.
    fn zones_set(library: &LibraryStore) -> Result<bool, RpcError> {
        Ok(
            match library.history().default_listener().map_err(refused)? {
                Some(listener) => !library
                    .history()
                    .zone_periods_of(listener)
                    .map_err(refused)?
                    .periods
                    .is_empty(),
                None => false,
            },
        )
    }

    /// One account has one sync at a time, by this key.
    fn sync_key(session: &ServiceSession) -> String {
        session.account_name.to_lowercase()
    }

    fn receipt(key: ritornel_contract::CommandId, status: ReceiptStatus) -> Receipt {
        match status {
            ReceiptStatus::Done => Receipt::done(key, None),
            ReceiptStatus::Accepted => Receipt::accepted(key, None),
        }
    }

    impl Core {
        fn lastfm_or_refuse(&self) -> Result<&Lastfm, RpcError> {
            self.lastfm().ok_or_else(not_set_up)
        }

        /// The session this server keeps, or why there is none.
        fn session(stores: &Stores) -> Result<ServiceSession, RpcError> {
            stores
                .server()
                .service_session(SERVICE)
                .map_err(refused)?
                .ok_or_else(not_signed_in)
        }

        pub(in crate::dispatch) fn lastfm_status(
            &self,
            stores: &Stores,
        ) -> Result<LastfmStatus, RpcError> {
            let lastfm = self.lastfm_or_refuse()?;
            let session = stores.server().service_session(SERVICE).map_err(refused)?;
            let (deliveries, imported, zones_set, held) = self
                .library(stores, |library| {
                    let zones_set = zones_set(library)?;
                    let Some(session) = &session else {
                        return Ok((Vec::new(), 0, zones_set, None));
                    };
                    Ok((
                        library
                            .history()
                            .delivery_counts(session.account)
                            .map_err(refused)?
                            .into_iter()
                            .map(|(state, count)| DeliveryCount {
                                state,
                                count: unsigned(count),
                            })
                            .collect(),
                        unsigned(
                            library
                                .history()
                                .imported_count(session.account)
                                .map_err(refused)?,
                        ),
                        zones_set,
                        library
                            .history()
                            .held_for_import(session.account)
                            .map_err(refused)?,
                    ))
                })
                .unwrap_or_default();
            let scrobbling_since = session.as_ref().and_then(|s| s.scrobble_from_ms);
            Ok(LastfmStatus {
                available: true,
                configured: lastfm.configured(),
                account: session.as_ref().map(|s| s.account_name.clone()),
                sign_in_again: session.as_ref().is_some_and(|s| s.sign_in_again),
                scrobbling_since_at_ms: scrobbling_since,
                // Said only while it holds something back: not while a new
                // sign-in holds everything back anyway.
                waiting_for_import_since_at_ms: held
                    .filter(|_| {
                        scrobbling_since.is_some()
                            && !session.as_ref().is_some_and(|s| s.sign_in_again)
                    })
                    .and_then(|held| held.since_ms),
                deliveries,
                imported,
                time_zones_set: zones_set,
                import: self.import_schedule(stores, session.as_ref()),
            })
        }

        /// The session an import would run as, or why none starts on its
        /// own: only the hub imports, and only when a sync could run.
        fn importable(&self, stores: &Stores) -> Result<ServiceSession, String> {
            if !self.is_hub() {
                return Err("this server is not the library's hub".to_owned());
            }
            if !self.lastfm().is_some_and(Lastfm::configured) {
                return Err("this server has no Last.fm API key and secret".to_owned());
            }
            let session = match stores.server().service_session(SERVICE) {
                Ok(Some(session)) => session,
                Ok(None) => return Err("not signed in".to_owned()),
                Err(failed) => return Err(failed.to_string()),
            };
            if session.sign_in_again {
                return Err("Last.fm refused the session: sign in again".to_owned());
            }
            match self.library(stores, |library| zones_set(library)) {
                Ok(true) => Ok(session),
                Ok(false) => {
                    Err("no zones: add one with `ritornelctl history time-zones add`".to_owned())
                }
                Err(failed) => Err(failed.message),
            }
        }

        /// Whether `account` is still held after a backup restore and has not
        /// yet tried an import since the restored library was opened.
        fn awaiting_restore_import(
            &self,
            stores: &Stores,
            account: ritornel_contract::Id,
            last_ended_ms: Option<i64>,
        ) -> bool {
            let Ok(Some(held)) = self.library(stores, |library| {
                library.history().held_for_import(account).map_err(refused)
            }) else {
                return false;
            };
            let boundary = held.since_ms.unwrap_or(held.taken_at_ms);
            last_ended_ms.is_none_or(|ended| ended < boundary)
        }

        /// Starts an import if `trigger` makes one due and none is queued
        /// or running. See "Last.fm" in docs/internals/history.md.
        pub(crate) fn import_if_due(&self, trigger: Trigger) -> Auto {
            self.with_stores(|stores| {
                let session = match self.importable(stores) {
                    Ok(session) => session,
                    Err(why) => return Auto::Off(why),
                };
                let (key, server) = (sync_key(&session), stores.server());
                let last = match server.active_job(SYNC_JOB, &key) {
                    Ok(Some(_)) => return Auto::Running,
                    Ok(None) => server.last_ended_job(SYNC_JOB, &key),
                    Err(failed) => Err(failed),
                };
                let last = match last {
                    Ok(last) => last.and_then(|job| job.finished_at_ms),
                    Err(failed) => return Auto::Failed(failed.to_string()),
                };
                let waiting_restore = self.awaiting_restore_import(stores, session.account, last);
                if !waiting_restore && !due(trigger, last, self.clock.now_ms()) {
                    return Auto::NotDue;
                }
                let started = ritornel_engine::new_id(self.clock.now_ms(), &*self.entropy)
                    .map_err(refused)
                    .and_then(|idempotency_key| {
                        let params = LastfmSyncParams {
                            command_id: idempotency_key.into(),
                            full: false,
                        };
                        self.start_sync(stores, &session, None, &params)
                    });
                match started {
                    Ok((job, true)) => Auto::Started(job.public_id),
                    Ok((_, false)) => Auto::Running,
                    Err(failed) => Auto::Failed(failed.message),
                }
            })
            .unwrap_or_else(|| Auto::Off("the server is stopping".to_owned()))
        }

        /// When the account was last imported and when it next is.
        fn import_schedule(
            &self,
            stores: &Stores,
            session: Option<&ServiceSession>,
        ) -> ImportSchedule {
            let server = stores.server();
            let (last, running) = session.map_or((None, false), |session| {
                let key = sync_key(session);
                (
                    server.last_ended_job(SYNC_JOB, &key).ok().flatten(),
                    server.active_job(SYNC_JOB, &key).ok().flatten().is_some(),
                )
            });
            let off = self.importable(stores).err();
            let (ended, now) = (
                last.as_ref().and_then(|job| job.finished_at_ms),
                self.clock.now_ms(),
            );
            let waiting_restore = session.is_some_and(|session| {
                self.awaiting_restore_import(stores, session.account, ended)
            });
            // Never imported, waiting on a post-restore import, or overdue:
            // the thread starts one within a minute.
            let after = |interval| {
                (off.is_none() && !running).then(|| {
                    ended
                        .filter(|&at| !waiting_restore && at <= now)
                        .map_or(now, |at| at.saturating_add(ms(interval)).max(now))
                })
            };
            ImportSchedule {
                next_at_ms: after(IMPORT_EVERY),
                on_open_after_at_ms: after(IMPORT_ON_OPEN_AFTER),
                last: last.as_ref().and_then(|ended| {
                    Some(LastImport {
                        ended_at_ms: ended.finished_at_ms?,
                        state: ended.state,
                        failure: ended.error.clone(),
                    })
                }),
                running,
                off,
            }
        }

        /// Queues a sync of the account's history, or finds the one that
        /// is queued or running.
        fn start_sync(
            &self,
            stores: &Stores,
            session: &ServiceSession,
            client: Option<ritornel_engine::Client>,
            params: &LastfmSyncParams,
        ) -> Result<(ritornel_engine::Job, bool), RpcError> {
            let command = Command {
                id: params.command_id.into(),
                fingerprint: fingerprint::<LastfmSync>(params)?,
            };
            let asked = SyncJobParams {
                command_id: params.command_id,
                full: params.full,
                asked_by: client.into(),
            };
            let new = NewJob {
                kind: SYNC_JOB,
                dedupe_key: sync_key(session),
                target_kind: "account",
                target: session.account,
                params_json: serde_json::to_string(&asked).unwrap_or_default(),
                session: client.map(|client| client.session),
            };
            // A full sync asked for while an incremental one is queued or
            // running is not dropped: that job reads the whole history, for
            // whoever asked for that.
            let (started, created) = stores
                .server()
                .start_job_upgrading(command, LastfmSync::NAME, new, move |active| {
                    let active = serde_json::from_str::<SyncJobParams>(active).ok()?;
                    if !asked.full || active.full {
                        return None;
                    }
                    serde_json::to_string(&SyncJobParams {
                        command_id: active.command_id,
                        full: true,
                        ..asked
                    })
                    .ok()
                })
                .map_err(refused)?;
            if created {
                self.publish_stored_job(stores, &started);
            }
            self.jobs.wake();
            Ok((started, created))
        }

        fn stopping_error() -> RpcError {
            RpcError::new(ErrorCode::Unavailable, "the server is stopping")
        }

        async fn blocking_stores<T: Send + 'static>(
            self: &std::sync::Arc<Self>,
            work: impl FnOnce(&Self, &Stores) -> Result<T, RpcError> + Send + 'static,
        ) -> Result<T, RpcError> {
            if super::super::lock(&self.sessions).closed {
                return Err(Self::stopping_error());
            }
            let core = std::sync::Arc::clone(self);
            Self::blocking_rpc(move || {
                if super::super::lock(&core.sessions).closed {
                    return Err(Self::stopping_error());
                }
                core.with_stores(|stores| work(&core, stores))
                    .ok_or_else(Self::stopping_error)?
            })
            .await
        }

        pub(in crate::dispatch) async fn lastfm_sign_in_start_async(
            self: &std::sync::Arc<Self>,
        ) -> Result<SignInStarted, RpcError> {
            let lastfm = self.lastfm_or_refuse()?;
            self.blocking_stores(|_, _| Ok(())).await?;
            let sign_in =
                ritornel_engine::new_id(self.clock.now_ms(), &*self.entropy).map_err(refused)?;
            let approval_url = lastfm.begin_sign_in(sign_in).await?;
            Ok(SignInStarted {
                service_auth_id: sign_in.into(),
                approval_url: ritornel_contract::SecretUrl::new(approval_url),
            })
        }

        /// The answer to `command`, a `lastfm.signInFinish` that finished
        /// before, from its receipt. The same ID with another request is
        /// refused.
        async fn sign_in_finished(
            self: &std::sync::Arc<Self>,
            command: Command,
            command_id: ritornel_contract::CommandId,
        ) -> Result<Option<SignInFinished>, RpcError> {
            let kept = self
                .blocking_stores(move |_, stores| {
                    stores.server().stored_result(command).map_err(refused)
                })
                .await?;
            kept.map(|kept| {
                let account = serde_json::from_str(&kept).map_err(|error| {
                    RpcError::new(
                        ErrorCode::Internal,
                        format!("the stored result of {}: {error}", LastfmSignInFinish::NAME),
                    )
                })?;
                Ok(SignInFinished {
                    receipt: receipt(command_id, ReceiptStatus::Done),
                    account: Some(account),
                })
            })
            .transpose()
        }

        pub(in crate::dispatch) async fn lastfm_sign_in_finish_async(
            self: &std::sync::Arc<Self>,
            session: &Session,
            params: SignInFinishParams,
        ) -> Result<SignInFinished, RpcError> {
            let lastfm = self.lastfm_or_refuse()?;
            let command = Command {
                id: params.command_id.into(),
                fingerprint: fingerprint::<LastfmSignInFinish>(&params)?,
            };
            // A sign-in this command finished, before a restart too, is
            // answered as it was, and nothing is signed in again.
            if let Some(finished) = self.sign_in_finished(command, params.command_id).await? {
                return Ok(finished);
            }
            let client = session.client();
            let finished = lastfm
                .finish_sign_in(params.service_auth_id.into(), |account| async move {
                    self.blocking_stores(move |core, stores| {
                        // The account in `library.db` and the session in
                        // `server.db`: a backup waits for both.
                        let _both = core.backups().map(Backups::writing_both);
                        core.library(stores, |library| {
                            keep_session(stores.server(), library, &account, client, command)
                                .map_err(refused)
                        })
                    })
                    .await?;
                    Ok(())
                })
                .await;
            let account = match finished {
                // Another call with this ID may have finished another
                // sign-in while this one waited, and dropped this one: it is
                // answered by that call's receipt, and refused as reused.
                Err(error) if error.data.code == ErrorCode::NotFound => {
                    return match self.sign_in_finished(command, params.command_id).await? {
                        Some(finished) => Ok(finished),
                        None => Err(error),
                    };
                }
                finished => finished?,
            };
            // A sign-in another command finished is answered from memory,
            // with nothing kept for this command: its receipt is kept here.
            // Where this command kept the session, its receipt was kept with
            // it, and this writes nothing.
            if let Some(account) = &account {
                let kept = serde_json::to_string(account).map_err(|error| {
                    RpcError::new(
                        ErrorCode::Internal,
                        format!("cannot keep a receipt: {error}"),
                    )
                })?;
                self.blocking_stores(move |_, stores| {
                    stores
                        .server()
                        .keep_result(command, LastfmSignInFinish::NAME, kept)
                        .map_err(refused)
                })
                .await?;
            }
            // Signed in again to the same account, the plays waiting go.
            if account.is_some() {
                self.wake_scrobbler();
            }
            Ok(SignInFinished {
                receipt: receipt(
                    params.command_id,
                    if account.is_some() {
                        ReceiptStatus::Done
                    } else {
                        ReceiptStatus::Accepted
                    },
                ),
                account,
            })
        }

        pub(in crate::dispatch) async fn lastfm_sign_out_async(
            self: &std::sync::Arc<Self>,
            params: KeyParams,
        ) -> Result<SignedOut, RpcError> {
            let command = Command {
                id: params.command_id.into(),
                fingerprint: fingerprint::<LastfmSignOut>(&params)?,
            };
            // Once this answers, nothing more is sent as the session ended.
            // Sent again after a newer sign-in, it signs nothing out.
            let change = match self.lastfm() {
                Some(lastfm) => Some(lastfm.hold().await),
                None => None,
            };
            let changed = self
                .blocking_stores(move |_, stores| {
                    stores
                        .server()
                        .change_once(
                            command,
                            LastfmSignOut::NAME,
                            SettingChange::SignOut {
                                service: SERVICE.to_owned(),
                            },
                        )
                        .map_err(refused)
                })
                .await?;
            if changed.now
                && let Some(lastfm) = self.lastfm()
            {
                lastfm.forget_now_playing();
                lastfm.clear_pending_sign_ins();
                lastfm.clear_refused();
            }
            drop(change);
            Ok(SignedOut {
                receipt: receipt(params.command_id, ReceiptStatus::Done),
                was_signed_in: changed.found,
            })
        }

        pub(in crate::dispatch) fn lastfm_sync(
            &self,
            stores: &Stores,
            caller: &Session,
            params: &LastfmSyncParams,
            show_paths: bool,
        ) -> Result<LastfmSyncStarted, RpcError> {
            self.lastfm_or_refuse()?.client()?;
            let session = Self::session(stores)?;
            // An imported play is dated in the zone the listener was in
            // that day, so the zones come first ("Last.fm" in
            // docs/internals/history.md).
            if !self.library(stores, |library| zones_set(library))? {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "say where you were first, so that each imported play falls on the right \
                     day: `ritornelctl history time-zones add <zone>`",
                )
                .with_reason(ErrorReason::NoTimeZones));
            }
            let (started, _) = self.start_sync(stores, &session, caller.client(), params)?;
            Ok(LastfmSyncStarted {
                receipt: receipt(params.command_id, ReceiptStatus::Accepted),
                job: job_for(&started, show_paths),
            })
        }

        pub(in crate::dispatch) async fn lastfm_set_scrobbling_async(
            self: &std::sync::Arc<Self>,
            params: ScrobblingParams,
        ) -> Result<ScrobblingSet, RpcError> {
            let command = Command {
                id: params.command_id.into(),
                fingerprint: fingerprint::<LastfmSetScrobbling>(&params)?,
            };
            // Turned off, nothing more is sent once this answers. Sent again
            // after a newer change, a sign-out included, it changes nothing,
            // and answers with scrobbling as it is.
            let change = match self.lastfm() {
                Some(lastfm) => Some(lastfm.hold().await),
                None => None,
            };
            let (changed_now, was_on, scrobbling_since) = self
                .blocking_stores(move |core, stores| {
                    // Computing `place` queries the host machine ID (which runs
                    // `ioreg` on macOS) and resolves the data dir path, so it
                    // stays on the blocking pool.
                    let place = params.on.then(|| core.dir.place()).flatten();
                    let was_on = stores
                        .server()
                        .service_session(SERVICE)
                        .map_err(refused)?
                        .is_some_and(|s| s.scrobble_from_ms.is_some());
                    let changed = stores
                        .server()
                        .change_once(
                            command,
                            LastfmSetScrobbling::NAME,
                            SettingChange::Scrobbling {
                                service: SERVICE.to_owned(),
                                on: params.on,
                                place,
                            },
                        )
                        .map_err(|error| match error {
                            ritornel_engine::Error::NotFound(_) => not_signed_in(),
                            ritornel_engine::Error::NoMachineId => no_machine_id(&error),
                            other => refused(other),
                        })?;
                    let session = stores.server().service_session(SERVICE).map_err(refused)?;
                    Ok((
                        changed.now,
                        was_on,
                        session.and_then(|s| s.scrobble_from_ms),
                    ))
                })
                .await?;
            if changed_now
                && was_on != params.on
                && let Some(lastfm) = self.lastfm()
            {
                lastfm.forget_now_playing();
            }
            drop(change);
            if changed_now {
                self.wake_scrobbler();
            }
            Ok(ScrobblingSet {
                receipt: receipt(params.command_id, ReceiptStatus::Done),
                scrobbling_since_at_ms: scrobbling_since,
            })
        }

        pub(in crate::dispatch) fn lastfm_report(
            &self,
            stores: &Stores,
            params: &LastfmReportParams,
        ) -> Result<LastfmReport, RpcError> {
            let session = Self::session(stores)?;
            let limit = params.limit.unwrap_or(50).min(MAX_DOUBTFUL);
            let report = self.library(stores, |library| {
                library
                    .history()
                    .import_report(session.account, usize::try_from(limit).unwrap_or(50))
                    .map_err(refused)
            })?;
            Ok(LastfmReport {
                account: session.account_name,
                imported: unsigned(report.imported),
                plays: unsigned(report.plays),
                matched_plays: unsigned(report.matched_plays),
                echoes: unsigned(report.echoes),
                joined_to_streams: unsigned(report.joined_to_streams),
                tracks: unsigned(report.tracks),
                matched_tracks: unsigned(report.matched_tracks),
                doubtful_tracks: unsigned(report.doubtful_tracks),
                doubtful_plays: unsigned(report.doubtful_plays),
                absent_tracks: unsigned(report.absent_tracks),
                absent_plays: unsigned(report.absent_plays),
                doubtful: report
                    .doubtful
                    .into_iter()
                    .map(|doubtful| DoubtfulTrack {
                        artist: doubtful.artist,
                        album: doubtful.album,
                        title: doubtful.title,
                        plays: unsigned(doubtful.plays),
                        doubt: doubtful.doubt.to_owned(),
                        candidates: doubtful
                            .candidates
                            .into_iter()
                            .map(|(title, artist)| NearlyMatched { title, artist })
                            .collect(),
                    })
                    .collect(),
                loved: unsigned(report.loved),
                loved_matched: unsigned(report.loved_matched),
                first_play_at_ms: report.first_ms,
                last_play_at_ms: report.last_ms,
            })
        }
    }
}

/// When the hub imports on its own, against a clock the test sets. No sync
/// runs: these look at which jobs are queued, and end them by hand.
#[cfg(all(test, feature = "lastfm"))]
mod tests {
    use ritornel_contract::CommandId;
    mod now_playing;
    mod resend;

    use std::sync::Arc;

    use ritornel_contract::{CONTRACT_VERSION, ErrorCode, Frame, Request, RequestId};
    use ritornel_engine::{
        Client, JobState, LibraryStore, OsEntropy, ServerStore, ServiceKey, SubjectKind,
    };
    use ritornel_lastfm::fake::{API_KEY, API_SECRET};
    use serde_json::{Value, json};

    use super::Core;
    use crate::data_dir::DataDir;
    use crate::dispatch::{CoreServices, OpenedStores};
    use crate::lastfm::{Auto, Lastfm, LastfmRun, SERVICE, SYNC_JOB, import_tick, keep_session};
    use crate::session::{Caller, Session, SessionGrant};
    use crate::testing::{Scratch, SetClock};

    /// 2026-11-16 12:00 UTC.
    const T0: i64 = 1_763_294_400_000;
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;

    /// A server with Last.fm set up and nothing to reach: nothing here
    /// sends a request.
    fn server(clock: &Arc<SetClock>) -> (Arc<Core>, Scratch) {
        server_at(clock, "http://127.0.0.1:9/2.0/".to_owned())
    }

    fn server_at(clock: &Arc<SetClock>, base_url: String) -> (Arc<Core>, Scratch) {
        server_with_dir(clock, base_url, |dir| dir)
    }

    fn server_with_dir(
        clock: &Arc<SetClock>,
        base_url: String,
        configure_dir: impl FnOnce(DataDir) -> DataDir,
    ) -> (Arc<Core>, Scratch) {
        let scratch = Scratch::new();
        let dir = configure_dir(DataDir::prepare(scratch.path().join("data")).unwrap());
        let store = ServerStore::open_in_memory(clock.clone(), Arc::new(OsEntropy)).unwrap();
        let core = core_on(clock, &dir, Arc::new(store), base_url);
        (core, scratch)
    }

    /// A server on `store`, as it starts: with Last.fm set up, nothing in
    /// memory, and its library opened when `store` already claims the hub role.
    fn core_on(
        clock: &Arc<SetClock>,
        dir: &DataDir,
        store: Arc<ServerStore>,
        base_url: String,
    ) -> Arc<Core> {
        let (identity, issued) = store.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
        let library = (identity.role == ritornel_engine::Role::Hub).then(|| {
            LibraryStore::open(
                &dir.library_db(),
                identity.server_id,
                clock.clone(),
                Arc::new(OsEntropy),
            )
            .unwrap()
        });
        Core::new(
            OpenedStores::new(store, library),
            &identity,
            dir,
            verifier,
            clock.clone(),
            Arc::new(OsEntropy),
            CoreServices {
                lastfm: Some(Lastfm::new(
                    LastfmRun {
                        credentials: Some(ritornel_lastfm::ApiCredentials::new(
                            API_KEY, API_SECRET,
                        )),
                        base_url: Some(base_url),
                        ..LastfmRun::default()
                    },
                    dir.root(),
                )),
                backups: Some(crate::backup::Backups::new(None)),
                ..Default::default()
            },
        )
        .unwrap()
    }

    async fn call_async(
        core: &Arc<Core>,
        session: &Arc<Session>,
        method: &str,
        params: Value,
    ) -> Result<Value, ErrorCode> {
        let request = Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        };
        let Frame::Response(response) =
            Core::dispatch_request_async(Arc::clone(core), Arc::clone(session), request).await
        else {
            panic!("a request gets a response");
        };
        response.outcome.map_err(|error| error.data.code)
    }

    fn call(
        core: &Core,
        session: &Session,
        method: &str,
        params: Value,
    ) -> Result<Value, ErrorCode> {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = core.dispatch(session, request) else {
            panic!("a request gets a response");
        };
        response.outcome.map_err(|error| error.data.code)
    }

    fn hello(core: &Core, kind: &str) -> Arc<Session> {
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let hello = json!({
            "name": "test",
            "kind": kind,
            "version": "1",
            "contractVersion": CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        });
        call(core, &session, "server.hello", hello).unwrap();
        session
    }

    fn key(byte: u8) -> Value {
        json!({ "commandId": CommandId::from(ritornel_contract::Id::from_bytes([byte; 16])) })
    }

    /// Signs in as an invented account, as a sign-in Last.fm approved
    /// would.
    fn sign_in(core: &Core) {
        core.with_library(|server, library| {
            let account = library
                .history()
                .ensure_service_account(SERVICE, "someone", None)
                .unwrap();
            server
                .save_service_session(SERVICE, account, "someone", &ServiceKey::new("k"), false)
                .unwrap();
        })
        .unwrap();
    }

    fn set_zone(core: &Core, session: &Session) {
        let mut zones = key(0x20);
        zones["periods"] = json!([{ "zoneName": "Europe/Helsinki" }]);
        call(core, session, "history.setTimeZones", zones).unwrap();
    }

    /// A hub, signed in, with a zone.
    fn hub(clock: &Arc<SetClock>) -> (Arc<Core>, Scratch, Arc<Session>) {
        let (core, scratch) = server(clock);
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xc0)).unwrap();
        sign_in(&core);
        set_zone(&core, &cli);
        (core, scratch, cli)
    }

    /// Looks as the Last.fm thread does when it wakes.
    fn tick(core: &Core, first: bool) -> Auto {
        import_tick(core, core.lastfm().unwrap(), first)
    }

    fn syncs(core: &Core) -> Vec<ritornel_engine::Job> {
        core.with_stores(|stores| stores.server().jobs(100).unwrap())
            .unwrap()
            .into_iter()
            .filter(|job| job.kind == SYNC_JOB)
            .collect()
    }

    /// Ends the sync that is queued, at the clock's time.
    fn end(core: &Core, state: JobState, failure: Option<&str>) {
        core.with_stores(|stores| {
            let job = stores
                .server()
                .active_job(SYNC_JOB, "someone")
                .unwrap()
                .unwrap();
            stores
                .server()
                .finish_job(job.id, state, failure.map(str::to_owned))
                .unwrap();
        })
        .unwrap();
    }

    #[tokio::test]
    async fn scrobbling_is_not_turned_on_where_the_machine_cannot_be_told() {
        use std::sync::atomic::{AtomicU8, Ordering};
        static MACHINE: AtomicU8 = AtomicU8::new(0);
        fn machine_id() -> Option<String> {
            match MACHINE.load(Ordering::SeqCst) {
                0 => crate::platform::machine_id(),
                1 => None,
                _ => Some("a machine".to_owned()),
            }
        }
        MACHINE.store(0, Ordering::SeqCst);
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch) =
            server_with_dir(&clock, "http://127.0.0.1:9/2.0/".to_owned(), |dir| {
                dir.on_machine(machine_id)
            });
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xc0)).unwrap();
        sign_in(&core);
        set_zone(&core, &cli);
        let scrobbling = |core: &Arc<Core>, byte: u8, on: bool| {
            let core = Arc::clone(core);
            async move {
                let session = hello(&core, "cli");
                let mut params = key(byte);
                params["on"] = json!(on);
                let request = Request {
                    id: RequestId::Number(1),
                    method: "lastfm.setScrobbling".to_owned(),
                    params: Some(params),
                };
                let Frame::Response(response) =
                    Core::dispatch_request_async(core, session, request).await
                else {
                    panic!("a request gets a response");
                };
                response.outcome.map_err(|error| {
                    let reason = error.data.details["reason"].as_str().unwrap().to_owned();
                    (error.data.code, reason)
                })
            }
        };
        let since = |core: &Core| {
            core.with_stores(|stores| stores.server().service_session(SERVICE).unwrap())
                .unwrap()
                .and_then(|session| session.scrobble_from_ms)
        };
        scrobbling(&core, 0xa1, true).await.unwrap();
        scrobbling(&core, 0xa2, false).await.unwrap();
        MACHINE.store(1, Ordering::SeqCst);
        // Sent again, what was done answers as it did. A new one is refused,
        // with nothing kept of it, and turning it off is not.
        assert!(scrobbling(&core, 0xa1, true).await.is_ok());
        let no_machine = (ErrorCode::Unavailable, "no_machine_id".to_owned());
        assert_eq!(scrobbling(&core, 0xa3, true).await, Err(no_machine));
        assert_eq!(since(&core), None);
        scrobbling(&core, 0xa4, false).await.unwrap();
        // Signed out, that is what it says.
        core.with_stores(|stores| stores.server().remove_service_session(SERVICE).unwrap());
        let signed_out = (ErrorCode::Unavailable, "not_signed_in".to_owned());
        assert_eq!(scrobbling(&core, 0xa3, true).await, Err(signed_out));
        // The machine told again, the same command turns it on.
        sign_in(&core);
        MACHINE.store(2, Ordering::SeqCst);
        scrobbling(&core, 0xa3, true).await.unwrap();
        assert!(since(&core).is_some());
    }

    fn schedule(core: &Core, session: &Session) -> Value {
        call(core, session, "lastfm.status", json!({})).unwrap()["import"].clone()
    }

    #[tokio::test]
    async fn a_settings_command_sent_again_never_undoes_a_newer_one() {
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch, cli) = hub(&clock);
        let scrobbling = |byte: u8, on: bool| {
            let (core, cli) = (Arc::clone(&core), Arc::clone(&cli));
            async move {
                let mut params = key(byte);
                params["on"] = json!(on);
                call_async(&core, &cli, "lastfm.setScrobbling", params).await
            }
        };
        let on = || {
            call(&core, &cli, "lastfm.status", json!({})).unwrap()["scrobblingSinceAtMs"]
                .is_number()
        };
        // On with A, off with B, then A again, as a client retrying a reply
        // it lost would: it stays off.
        scrobbling(0xa1, true).await.unwrap();
        scrobbling(0xb1, false).await.unwrap();
        let again = scrobbling(0xa1, true).await.unwrap();
        assert!(!on());
        assert_eq!(again["scrobblingSinceAtMs"], Value::Null);
        // The same key with other params is refused.
        assert_eq!(
            scrobbling(0xb1, true).await,
            Err(ErrorCode::IdempotencyMismatch)
        );
        assert!(!on());

        // Sent again once signed out, it answers as it is, and a new one is
        // refused, with nothing kept of it.
        call_async(&core, &cli, "lastfm.signOut", key(0xa4))
            .await
            .unwrap();
        assert!(scrobbling(0xa1, true).await.is_ok());
        assert_eq!(scrobbling(0xc1, true).await, Err(ErrorCode::Unavailable));
        sign_in(&core);
        scrobbling(0xc1, true).await.unwrap();
        assert!(on());
        scrobbling(0xc2, false).await.unwrap();

        // A sign-out sent again after a new sign-in signs nothing out.
        let signed_out = call_async(&core, &cli, "lastfm.signOut", key(0xa2))
            .await
            .unwrap();
        assert_eq!(signed_out["wasSignedIn"], true);
        sign_in(&core);
        let again = call_async(&core, &cli, "lastfm.signOut", key(0xa2))
            .await
            .unwrap();
        assert_eq!(again["wasSignedIn"], true);
        let status = call(&core, &cli, "lastfm.status", json!({})).unwrap();
        assert_eq!(status["account"], "someone");

        // Watching: off with A, on with B, then A again stays on.
        let watching = |byte: u8, on: bool| {
            let mut params = key(byte);
            params["on"] = json!(on);
            call(&core, &cli, "sources.setWatching", params).unwrap()
        };
        watching(0xa3, false);
        watching(0xb3, true);
        watching(0xa3, false);
        assert!(
            core.with_stores(|stores| stores.server().watching().unwrap())
                .unwrap()
        );
    }

    #[test]
    fn the_hub_imports_when_it_starts_and_then_every_six_hours() {
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch) = server(&clock);
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xc0)).unwrap();
        // Not signed in, then no zones: nothing starts.
        assert_eq!(tick(&core, true), Auto::Off("not signed in".to_owned()));
        sign_in(&core);
        assert!(matches!(tick(&core, true), Auto::Off(why) if why.starts_with("no zones")));
        let off = schedule(&core, &cli)["off"].as_str().unwrap().to_owned();
        assert!(off.starts_with("no zones"), "{off}");
        set_zone(&core, &cli);

        // The hub starts: an import is queued, and the next look finds it.
        let Auto::Started(started) = tick(&core, true) else {
            panic!("an import at the start");
        };
        assert_eq!(tick(&core, false), Auto::Running);
        assert_eq!(schedule(&core, &cli), json!({ "running": true }));
        let jobs = syncs(&core);
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            (jobs[0].public_id, jobs[0].state),
            (started, JobState::Queued)
        );
        assert!(
            jobs[0].params_json.contains("\"full\":false"),
            "{}",
            jobs[0].params_json
        );

        // It ends; the timer starts the next six hours after, and not
        // before.
        end(&core, JobState::Succeeded, None);
        assert_eq!(
            schedule(&core, &cli),
            json!({
                "last": { "endedAtMs": T0, "state": "succeeded" },
                "running": false,
                "nextAtMs": T0 + 6 * HOUR,
                "onOpenAfterAtMs": T0 + HOUR,
            })
        );
        clock.set(T0 - MINUTE);
        let due_now = schedule(&core, &cli);
        assert_eq!(due_now["nextAtMs"], T0 - MINUTE);
        assert_eq!(due_now["onOpenAfterAtMs"], T0 - MINUTE);
        clock.set(T0 + 6 * HOUR - MINUTE);
        assert_eq!(tick(&core, false), Auto::NotDue);
        clock.set(T0 + 6 * HOUR);
        assert!(matches!(tick(&core, false), Auto::Started(_)));
        assert_eq!(syncs(&core).len(), 2);

        // A hub started again imports at once, however recent the last.
        end(&core, JobState::Succeeded, None);
        assert_eq!(tick(&core, false), Auto::NotDue);
        assert!(matches!(tick(&core, true), Auto::Started(_)));
    }

    #[test]
    fn opening_a_client_imports_once_the_last_import_is_an_hour_old() {
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch, _) = hub(&clock);
        assert!(matches!(tick(&core, true), Auto::Started(_)));
        end(&core, JobState::Succeeded, None);

        // The app opens half an hour later: nothing.
        clock.set(T0 + 30 * MINUTE);
        hello(&core, "desktop");
        assert_eq!(tick(&core, false), Auto::NotDue);
        // `ritornelctl` is no app opening, however late.
        clock.set(T0 + 2 * HOUR);
        hello(&core, "cli");
        assert_eq!(tick(&core, false), Auto::NotDue);
        assert_eq!(syncs(&core).len(), 1);
        // The app opens two hours later: an import.
        hello(&core, "desktop");
        assert!(matches!(tick(&core, false), Auto::Started(_)));
        assert_eq!(syncs(&core).len(), 2);
        // Opened again while it runs: the same one.
        hello(&core, "desktop");
        assert_eq!(tick(&core, false), Auto::Running);
        assert_eq!(syncs(&core).len(), 2);
    }

    #[test]
    fn a_sync_by_hand_is_joined_and_counts_as_an_import() {
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch, cli) = hub(&clock);
        let mut params = key(0x51);
        params["full"] = json!(false);
        let manual = call(&core, &cli, "lastfm.sync", params).unwrap();

        // Every trigger finds it queued and starts no other.
        assert_eq!(tick(&core, true), Auto::Running);
        hello(&core, "desktop");
        assert_eq!(tick(&core, false), Auto::Running);
        let jobs = syncs(&core);
        assert_eq!(jobs.len(), 1);
        let job = ritornel_contract::JobId::from(jobs[0].public_id);
        assert_eq!(manual["job"]["jobId"], job.to_string());

        // Once it has ended, it is the last import.
        end(&core, JobState::Succeeded, None);
        clock.set(T0 + 10 * MINUTE);
        hello(&core, "desktop");
        assert_eq!(tick(&core, false), Auto::NotDue);
        assert_eq!(schedule(&core, &cli)["last"]["endedAtMs"], T0);
    }

    #[tokio::test]
    async fn a_full_sync_asked_for_while_one_runs_reads_the_whole_history_in_that_job() {
        use ritornel_lastfm::fake::{FakeLastfm, FakeScrobble};
        let now_s = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        };
        let fake = FakeLastfm::start(
            "someone",
            vec![FakeScrobble::new(
                now_s() - 86_400,
                "Calla Brandt",
                "Glasshouse",
                "Low Tide",
            )],
        );
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch) = server_at(&clock, fake.base_url());
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xc0)).unwrap();
        sign_in(&core);
        set_zone(&core, &cli);
        let sync = |byte: u8, full: bool| {
            let mut params = key(byte);
            params["full"] = json!(full);
            call(&core, &cli, "lastfm.sync", params).unwrap()["job"]["jobId"].clone()
        };
        let run = || {
            core.with_stores(|stores| {
                stores
                    .server()
                    .claim_job(ritornel_contract::Id::from_bytes([0xb0; 16]))
            })
            .unwrap()
            .unwrap()
            .unwrap()
        };
        // A first sync reads everything there is, and leaves a cursor.
        sync(0x51, false);
        let first = run();
        crate::lastfm::run_sync(&core, first, &Arc::default()).await;

        // A scrobble from long before the cursor turns up, as one a full
        // read alone finds.
        fake.add([FakeScrobble::new(
            now_s() - 60 * 86_400,
            "Calla Brandt",
            "Glasshouse",
            "High Water",
        )]);
        // An incremental sync is running when a full one is asked for: the
        // full one is that job, and is not dropped.
        let incremental = sync(0x52, false);
        let running = run();
        assert_eq!(sync(0x53, true), incremental);
        assert!(!running.params_json.contains("\"full\":true"));
        let row = running.public_id;
        crate::lastfm::run_sync(&core, running, &Arc::default()).await;
        let ended = core
            .with_stores(|stores| stores.server().job(row).unwrap().unwrap())
            .unwrap();
        assert_eq!(ended.state, JobState::Succeeded);
        assert!(
            ended.params_json.contains("\"full\":true"),
            "{}",
            ended.params_json
        );
        let stored = core
            .with_library(|server, library| {
                let account = server.service_session(SERVICE).unwrap().unwrap().account;
                library.history().imported_count(account).unwrap()
            })
            .unwrap();
        assert_eq!(stored, 2, "the full read found the old scrobble");
        assert_eq!(syncs(&core).len(), 2);
    }

    #[tokio::test]
    async fn lastfm_sync_preserves_nul_tracks_and_deduplicates_nfc_nfd() {
        use ritornel_lastfm::fake::{FakeLastfm, FakeScrobble};
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let at = now_s - 3600;
        let fake = FakeLastfm::start(
            "someone",
            vec![
                FakeScrobble::new(at, "A", "B\0C", "D"),
                FakeScrobble::new(at, "A", "B", "C\0D"),
                FakeScrobble::new(
                    at + 60,
                    "Caf\u{00e9}",
                    "R\u{00e9}sum\u{00e9}",
                    "Na\u{00ef}ve",
                ),
                FakeScrobble::new(
                    at + 120,
                    "So\u{0308}ren Lind",
                    "Se\u{0301}pia",
                    "Ma\u{030a}ne",
                ),
            ],
        );
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch) = server_at(&clock, fake.base_url());
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xd0)).unwrap();
        sign_in(&core);
        set_zone(&core, &cli);

        // Seed one pre-upgrade lfm1 observation in NFC for the at + 120 scrobble
        // that FakeLastfm will return in NFD.
        let mut legacy_key = Vec::with_capacity(32);
        legacy_key.extend_from_slice(b"lfm1");
        legacy_key.extend_from_slice(&(at + 120).to_be_bytes());
        legacy_key.extend_from_slice(&[0x55; 16]);
        legacy_key.extend_from_slice(&0u32.to_be_bytes());
        core.with_library(|server, library| {
            let account = server.service_session(SERVICE).unwrap().unwrap().account;
            let at_ms = i64::try_from((at + 120) * 1000).unwrap();
            let batch = ritornel_source::Batch {
                records: vec![ritornel_source::ImportRecord {
                    source_key: legacy_key,
                    played_at_ms: at_ms,
                    track: ritornel_source::TrackText {
                        artist: "S\u{00f6}ren Lind".to_owned(),
                        album: Some("S\u{00e9}pia".to_owned()),
                        title: "M\u{00e5}ne".to_owned(),
                    },
                    ids: ritornel_source::Identifiers::default(),
                    payload_json: "{}".to_owned(),
                }],
                span: ritornel_source::Span {
                    from_ms: at_ms - 60_000,
                    to_ms: at_ms + 60_000,
                },
                cursor: "{}".to_owned(),
            };
            library
                .history()
                .ingest(ritornel_engine::Observations::Imports {
                    account,
                    batch: &batch,
                    full: false,
                })
                .unwrap();
        })
        .unwrap();
        assert_eq!(
            call(&core, &cli, "lastfm.status", json!({})).unwrap()["imported"],
            1
        );

        let run_sync_once = |byte: u8, full: bool| {
            let mut params = key(byte);
            params["full"] = json!(full);
            call(&core, &cli, "lastfm.sync", params).unwrap();
            core.with_stores(|stores| {
                stores
                    .server()
                    .claim_job(ritornel_contract::Id::from_bytes([0xb1; 16]))
            })
            .unwrap()
            .unwrap()
            .unwrap()
        };

        // First sync imports the two distinct NUL-bearing tracks and the NFC
        // Café scrobble while matching the existing lfm1 row (1 -> 4).
        let first = run_sync_once(0xd1, false);
        let first_id = first.public_id;
        crate::lastfm::run_sync(&core, first, &Arc::default()).await;
        let status1 = call(&core, &cli, "lastfm.status", json!({})).unwrap();
        assert_eq!(status1["imported"], 4);
        let job1 = core
            .with_stores(|stores| stores.server().job(first_id).unwrap().unwrap())
            .unwrap();
        assert_eq!(job1.state, JobState::Succeeded);
        let summary1: serde_json::Value =
            serde_json::from_str(job1.checkpoint_json.as_deref().unwrap()).unwrap();
        assert_eq!(
            (summary1["new"].as_u64(), summary1["gone"].as_u64()),
            (Some(3), Some(0))
        );

        // Replace the NFC Café scrobble on FakeLastfm with its NFD equivalent
        // and run a full sync on the same hub: counts stay 4 with 0 new and 0 gone.
        fake.remove_at(at + 60);
        fake.add([FakeScrobble::new(
            at + 60,
            "Cafe\u{0301}",
            "Re\u{0301}sume\u{0301}",
            "Nai\u{0308}ve",
        )]);
        let second = run_sync_once(0xd2, true);
        let second_id = second.public_id;
        crate::lastfm::run_sync(&core, second, &Arc::default()).await;
        let status2 = call(&core, &cli, "lastfm.status", json!({})).unwrap();
        assert_eq!(status2["imported"], 4);
        let job2 = core
            .with_stores(|stores| stores.server().job(second_id).unwrap().unwrap())
            .unwrap();
        assert_eq!(job2.state, JobState::Succeeded);
        let summary2: serde_json::Value =
            serde_json::from_str(job2.checkpoint_json.as_deref().unwrap()).unwrap();
        assert_eq!(
            (summary2["new"].as_u64(), summary2["gone"].as_u64()),
            (Some(0), Some(0))
        );
        assert!(fake.scrobbled().is_empty());
    }

    /// A session of `kind`'s own, holding every permission.
    fn caller(core: &Core, byte: u8, kind: SubjectKind) -> (Arc<Session>, Who) {
        let session = ritornel_contract::Id::from_bytes([byte; 16]);
        let opened = core
            .open_session_as(
                Caller {
                    client: Some(Client { session, kind }),
                    grant: SessionGrant::OWNER,
                },
                None,
            )
            .unwrap();
        let hello = json!({
            "name": "test",
            "kind": "cli",
            "version": "1",
            "contractVersion": CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        });
        call(core, &opened, "server.hello", hello).unwrap();
        (
            opened,
            Some((
                ritornel_contract::SessionId::from(session).to_string(),
                kind.as_str().to_owned(),
            )),
        )
    }

    /// The session and the kind a write was made for, if any.
    type Who = Option<(String, String)>;

    /// Who each revision of `method` was made for, newest first.
    fn revised(core: &Core, session: &Session, method: &str) -> Vec<Who> {
        let page = call(core, session, "ops.revisions", json!({})).unwrap();
        page["revisions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|revision| revision["method"] == method)
            .map(|revision| {
                Some((
                    revision.get("actorSessionId")?.as_str()?.to_owned(),
                    revision.get("actorKind")?.as_str()?.to_owned(),
                ))
            })
            .collect()
    }

    #[tokio::test]
    async fn a_sign_in_and_a_sync_by_hand_are_their_callers_and_an_automatic_one_is_no_ones() {
        use ritornel_lastfm::fake::{FakeLastfm, FakeScrobble};
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let scrobble = |ago: u64, title: &str| {
            FakeScrobble::new(now_s - ago, "Calla Brandt", "Glasshouse", title)
        };
        let fake = FakeLastfm::start("someone", vec![scrobble(86_400, "Low Tide")]);
        fake.set_loved(vec![("Calla Brandt", "Low Tide", now_s - 80_000)]);
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch) = server_at(&clock, fake.base_url());
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xc0)).unwrap();
        set_zone(&core, &cli);
        let (agent, by_agent) = caller(&core, 0x7b, SubjectKind::Agent);
        let (token, by_token) = caller(&core, 0x7a, SubjectKind::Person);
        let run = async || {
            let job = core
                .with_stores(|stores| {
                    stores
                        .server()
                        .claim_job(ritornel_contract::Id::from_bytes([0xb0; 16]))
                })
                .unwrap()
                .unwrap()
                .unwrap();
            crate::lastfm::run_sync(&core, job, &Arc::default()).await;
        };
        let sync = |session: &Session, byte: u8, full: bool| {
            let mut params = key(byte);
            params["full"] = json!(full);
            call(&core, session, "lastfm.sync", params).unwrap();
        };

        // The account is added by whoever finished signing in to it.
        let started = call_async(&core, &agent, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        let mut finish = key(0x31);
        finish["serviceAuthId"] = started["serviceAuthId"].clone();
        let done = call_async(&core, &agent, "lastfm.signInFinish", finish)
            .await
            .unwrap();
        assert_eq!(done["account"], "someone");
        assert_eq!(revised(&core, &cli, "history.addAccount"), [by_agent]);

        // An import the hub starts by itself is no one's.
        assert!(matches!(tick(&core, true), Auto::Started(_)));
        run().await;
        assert_eq!(revised(&core, &cli, "history.ingest"), [None]);
        assert_eq!(revised(&core, &cli, "history.loves"), [None]);

        // One asked for is its caller's, and what it read is still the
        // account's to have said.
        fake.add([scrobble(3_600, "High Water")]);
        fake.set_loved(vec![
            ("Calla Brandt", "Low Tide", now_s - 80_000),
            ("Calla Brandt", "High Water", now_s - 3_000),
        ]);
        sync(&token, 0x51, false);
        run().await;
        assert_eq!(
            revised(&core, &cli, "history.ingest"),
            [by_token.clone(), None]
        );
        assert_eq!(
            revised(&core, &cli, "history.loves"),
            [by_token.clone(), None]
        );
        let loves = call(
            &core,
            &cli,
            "ops.table",
            json!({ "db": "library", "table": "listener_rating" }),
        )
        .unwrap();
        let columns = loves["columns"].as_array().unwrap();
        let of = |name: &str| columns.iter().position(|column| column["name"] == name);
        let (kind, endpoint) = (of("actor_kind").unwrap(), of("endpoint_id").unwrap());
        for love in loves["rows"].as_array().unwrap() {
            assert!(love[kind].is_null() && !love[endpoint].is_null(), "{love}");
        }

        // A full sync asked for by another while one waits is theirs.
        fake.add([scrobble(1_800, "Slack Water")]);
        sync(&agent, 0x52, false);
        core.with_stores(|stores| {
            let queued = stores
                .server()
                .active_job(SYNC_JOB, "someone")
                .unwrap()
                .unwrap();
            assert!(queued.params_json.contains("\"sessionKind\":\"agent\""));
        });
        sync(&token, 0x53, true);
        run().await;
        assert_eq!(revised(&core, &cli, "history.ingest")[0], by_token);
    }

    #[test]
    fn a_sync_job_an_older_server_queued_is_no_ones() {
        let old = json!({
            "commandId": CommandId::from(ritornel_contract::Id::from_bytes([1; 16])), "full": true
        });
        let read: crate::lastfm::SyncJobParams = serde_json::from_value(old).unwrap();
        assert!(read.full);
        assert_eq!(read.asked_by.client(), None);
    }

    #[test]
    fn a_sync_job_keeps_its_row_shape_and_reads_what_it_does_not_know() {
        let command = CommandId::from(ritornel_contract::Id::from_bytes([1; 16]));
        let session = ritornel_contract::Id::from_bytes([2; 16]);
        let kept = crate::lastfm::SyncJobParams {
            command_id: command,
            full: true,
            asked_by: crate::jobs::AskedBy::default(),
        };
        let shape = json!({
            "commandId": command, "full": true, "session": null, "sessionKind": null
        });
        assert_eq!(serde_json::to_value(kept).unwrap(), shape);
        // A row a later server wrote, with a field this one does not know
        // and who asked, still reads.
        let later = json!({
            "commandId": command, "full": true, "session": session,
            "sessionKind": "agent", "futureField": 1
        });
        let read: crate::lastfm::SyncJobParams = serde_json::from_value(later).unwrap();
        assert!(read.full);
        assert_eq!(read.command_id, command);
        assert!(read.asked_by.client().is_some());
    }

    #[tokio::test]
    async fn answers_that_could_not_be_recorded_are_recorded_whatever_the_session_has_become() {
        use ritornel_engine::Settled;
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch, _cli) = hub(&clock);
        let store = crate::lastfm::CoreScrobbleStore(Arc::clone(&core));
        let lastfm = core.lastfm().unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let left = || vec![(999, Settled::Unknown("no answer".to_owned()))];
        // Refused since, the session sends nothing, and what it had sent is
        // recorded all the same.
        core.with_stores(|stores| {
            stores
                .server()
                .refuse_service_session(SERVICE, "k")
                .unwrap()
        });
        lastfm.leave_unsettled(left()).await;
        crate::lastfm::scrobble_once(lastfm, &store, &stop).await;
        assert_eq!(lastfm.unsettled_count().await, 0);
        // Signed out, the same.
        core.with_stores(|stores| stores.server().remove_service_session(SERVICE).unwrap());
        lastfm.leave_unsettled(left()).await;
        crate::lastfm::scrobble_once(lastfm, &store, &stop).await;
        assert_eq!(lastfm.unsettled_count().await, 0);
    }

    #[test]
    fn a_failure_waits_for_the_next_trigger_and_a_refused_session_stops_imports() {
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch, cli) = hub(&clock);
        assert!(matches!(tick(&core, true), Auto::Started(_)));
        end(&core, JobState::Failed, Some("Last.fm: offline"));
        assert_eq!(
            schedule(&core, &cli)["last"],
            json!({ "endedAtMs": T0, "state": "failed", "failure": "Last.fm: offline" })
        );

        // Not tried again straight away, nor on an app opening within the
        // hour; tried again by the first trigger after it.
        clock.set(T0 + MINUTE);
        assert_eq!(tick(&core, false), Auto::NotDue);
        clock.set(T0 + 59 * MINUTE);
        hello(&core, "desktop");
        assert_eq!(tick(&core, false), Auto::NotDue);
        clock.set(T0 + 61 * MINUTE);
        hello(&core, "desktop");
        assert!(matches!(tick(&core, false), Auto::Started(_)));
        end(&core, JobState::Failed, Some("Last.fm: offline"));

        // Last.fm refuses the session: nothing starts by itself, whatever
        // the trigger, until a new sign-in.
        core.with_stores(|stores| {
            stores
                .server()
                .refuse_service_session(SERVICE, "k")
                .unwrap()
        });
        let refused = Auto::Off("Last.fm refused the session: sign in again".to_owned());
        assert_eq!(tick(&core, true), refused);
        clock.set(T0 + 24 * HOUR);
        hello(&core, "desktop");
        assert_eq!(tick(&core, false), refused);
        assert_eq!(tick(&core, false), refused);
        let after = schedule(&core, &cli);
        assert_eq!(after["off"], "Last.fm refused the session: sign in again");
        assert_eq!(after.get("nextAtMs"), None);
        assert_eq!(syncs(&core).len(), 2);
        sign_in(&core);
        assert!(matches!(tick(&core, false), Auto::Started(_)));
    }

    #[test]
    fn a_server_that_is_not_the_hub_never_imports() {
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch) = server(&clock);
        // A session in server.db, and no library: this server holds none.
        core.with_stores(|stores| {
            let account = ritornel_contract::Id::from_bytes([7; 16]);
            stores
                .server()
                .save_service_session(SERVICE, account, "someone", &ServiceKey::new("k"), false)
                .unwrap();
        })
        .unwrap();
        let off = Auto::Off("this server is not the library's hub".to_owned());
        assert_eq!(tick(&core, true), off);
        clock.set(T0 + 24 * HOUR);
        let desktop = hello(&core, "desktop");
        assert_eq!(tick(&core, false), off);
        assert_eq!(tick(&core, false), off);
        assert!(syncs(&core).is_empty());
        assert_eq!(
            schedule(&core, &desktop)["off"],
            "this server is not the library's hub"
        );
    }

    #[test]
    fn the_account_a_history_comes_from_is_no_music_folder() {
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch, cli) = hub(&clock);
        let listed = call(&core, &cli, "sources.list", json!({})).unwrap();
        assert_eq!(listed["sources"], json!([]));
    }

    #[tokio::test]
    async fn restore_holds_are_reported_and_auto_imported_per_account() {
        let clock = Arc::new(SetClock::at(T0));
        let (core, scratch, cli) = hub(&clock);
        let sign_in_as = |name: &str, key_str: &str| {
            core.with_library(|server, library| {
                let account = library
                    .history()
                    .ensure_service_account(SERVICE, name, None)
                    .unwrap();
                server
                    .save_service_session(SERVICE, account, name, &ServiceKey::new(key_str), false)
                    .unwrap();
                account
            })
            .unwrap()
        };
        let end_for = |name: &str, state: JobState, failure: Option<&str>| {
            core.with_stores(|stores| {
                let job = stores.server().active_job(SYNC_JOB, name).unwrap().unwrap();
                stores
                    .server()
                    .finish_job(job.id, state, failure.map(str::to_owned))
                    .unwrap();
            })
            .unwrap();
        };

        // Account A ("someone") and Account B ("another") both exist; Account B
        // synced 10 minutes before the backup.
        let first = sign_in_as("someone", "k1");
        let second = sign_in_as("another", "k2");
        assert!(matches!(tick(&core, true), Auto::Started(_)));
        end_for("another", JobState::Succeeded, None);

        // Switch back to Account A, turn scrobbling on for both accounts, and
        // simulate a backup + restore 10 minutes later.
        sign_in_as("someone", "k1");
        let mut on = key(0x61);
        on["on"] = json!(true);
        call_async(&core, &cli, "lastfm.setScrobbling", on)
            .await
            .unwrap();

        let backup_at = T0 + 10 * MINUTE;
        let restored_at = T0 + 15 * MINUTE;
        clock.set(restored_at);
        assert!(
            ritornel_engine::backup::hold_sending(
                &scratch.path().join("data").join("library.db"),
                backup_at,
            )
            .unwrap()
        );
        core.with_library(|_, library| library.history().opened_restored(Some(first)).unwrap())
            .unwrap();

        // Account A is held; releasing Account A clears only Account A.
        let status_a_held = call(&core, &cli, "lastfm.status", json!({})).unwrap();
        assert_eq!(
            status_a_held["waitingForImportSinceAtMs"],
            json!(restored_at)
        );
        assert!(
            core.with_library(|_, library| library.history().release_hold(first).unwrap())
                .unwrap()
        );
        let status_a_free = call(&core, &cli, "lastfm.status", json!({})).unwrap();
        assert_eq!(status_a_free["waitingForImportSinceAtMs"], Value::Null);

        // Switching to Account B shows Account B is still held and schedules an
        // immediate import even though B synced only 15 minutes earlier.
        sign_in_as("another", "k2");
        let mut on_b = key(0x62);
        on_b["on"] = json!(true);
        call_async(&core, &cli, "lastfm.setScrobbling", on_b)
            .await
            .unwrap();
        let status_b = call(&core, &cli, "lastfm.status", json!({})).unwrap();
        assert_eq!(status_b["waitingForImportSinceAtMs"], json!(restored_at));
        assert_eq!(status_b["import"]["nextAtMs"], json!(restored_at));

        // A timer tick starts B's post-restore import immediately.
        assert!(matches!(tick(&core, false), Auto::Started(_)));
        // If that attempt fails, normal backoff applies (no tight retry loop).
        end_for("another", JobState::Failed, Some("offline"));
        assert_eq!(tick(&core, false), Auto::NotDue);

        // Once B reconciles and releases its hold, B is no longer waiting.
        assert!(
            core.with_library(|_, library| library.history().release_hold(second).unwrap())
                .unwrap()
        );
        let status_b_free = call(&core, &cli, "lastfm.status", json!({})).unwrap();
        assert_eq!(status_b_free["waitingForImportSinceAtMs"], Value::Null);
    }

    #[test]
    fn sign_out_does_not_deadlock_a_single_blocking_thread_while_a_batch_settles() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use ritornel_lastfm::{NotShown, Outcome, Playing, Sent, SessionKey, ToScrobble, Unsent};

        use crate::lastfm::{CoreScrobbleStore, ScrobbleClient, send_due};

        struct GatedClient {
            entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
            sent: Arc<AtomicUsize>,
        }

        impl ScrobbleClient for GatedClient {
            async fn scrobble(&self, _: &SessionKey, plays: &[ToScrobble]) -> Result<Sent, Unsent> {
                self.sent.fetch_add(1, Ordering::SeqCst);
                if let Some(entered) = self.entered.lock().unwrap().take() {
                    let _ = entered.send(());
                }
                let release = self.release.lock().unwrap().take();
                if let Some(release) = release {
                    let _ = release.await;
                }
                Ok(plays
                    .iter()
                    .map(|play| Outcome::Accepted {
                        artist: play.artist.clone(),
                        title: play.title.clone(),
                    })
                    .collect())
            }

            async fn now_playing(&self, _: &SessionKey, _: &Playing) -> Result<(), NotShown> {
                Ok(())
            }
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let h = now_playing::Hub::new();
            h.sign_in().await;
            h.switch(0x70, true).await;
            // Stage two plays (two batches if limited, or verify one batch settles
            // cleanly on the single blocking thread while sign-out is waiting).
            let appearance: ritornel_contract::Id =
                serde_json::from_value::<ritornel_contract::TrackId>(h.songs[0]["trackId"].clone())
                    .unwrap()
                    .into();
            let peer = h.peer(0x71, false);
            let copies = call(
                &h.core,
                &peer,
                "link.copies",
                json!({ "trackId": ritornel_contract::TrackId::from(appearance) }),
            )
            .unwrap();
            let copy = &copies["copies"][0];
            let asset: ritornel_contract::AudioAssetId =
                serde_json::from_value(copy["audioAssetId"].clone()).unwrap();
            let item: ritornel_contract::SourceItemId =
                serde_json::from_value(copy["sourceItemId"].clone()).unwrap();
            let start = T0 + MINUTE;
            h.clock.set(start + MINUTE);
            h.core
                .with_library(|server, library| {
                    let record = ritornel_engine::ListenRecord {
                        record_version: ritornel_engine::LISTEN_RECORD_VERSION,
                        observation_id: ritornel_contract::Id::from_bytes([0x72; 16]).into(),
                        listener_id: library
                            .history()
                            .default_listener()
                            .unwrap()
                            .unwrap()
                            .into(),
                        actor_session_id: None,
                        played_on_server_id: h.core.server_id().into(),
                        track_id: appearance.into(),
                        audio_asset_id: asset,
                        copy_kind: "master".to_owned(),
                        player_id: None,
                        hardware_kind: None,
                        via: None,
                        source_item_id: ritornel_contract::Id::from(item).into(),
                        source_revision_number: copy["revision"].as_i64().unwrap(),
                        started_at_ms: start,
                        zone_name: Some("Europe/Helsinki".to_owned()),
                        started_mono_ms: start - T0,
                        boot_id: ritornel_contract::Id::from_bytes([0xb0; 16]).into(),
                        start_reason: "user_pick".to_owned(),
                        continues_observation_id: None,
                        start_position_ms: 0,
                        track_duration_ms: 43_100,
                        played_ms: 43_000,
                        heard_ranges: vec![[0, 43_000]],
                        heard_ranges_approximate: false,
                        max_position_ms: 43_000,
                        seek_count: 0,
                        pause_count: 0,
                        end_position_ms: 43_000,
                        end_reason: "finished".to_owned(),
                        ended_at_ms: start + 43_000,
                        handoff_mono_ms: None,
                        ended_mono_ms: Some(start - T0 + 43_000),
                        context_kind: "album".to_owned(),
                        context_id: None,
                        shuffle: false,
                        output_name: None,
                        platform: None,
                    };
                    library
                        .history()
                        .ingest(ritornel_engine::Observations::Listen {
                            record: &record,
                            stamps: ritornel_engine::SendStamps {
                                sent_at_ms: start + MINUTE,
                                sent_mono_ms: start - T0 + MINUTE,
                                sent_boot: ritornel_contract::Id::from_bytes([0xb0; 16]),
                            },
                        })
                        .unwrap();
                    let session = server.service_session(SERVICE).unwrap().unwrap();
                    library
                        .history()
                        .plan_deliveries(session.account, session.scrobble_from_ms.unwrap())
                        .unwrap();
                })
                .unwrap();

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let sent = Arc::new(AtomicUsize::new(0));
            let scrobbler = tokio::spawn({
                let core = Arc::clone(&h.core);
                let sent = Arc::clone(&sent);
                async move {
                    let store = CoreScrobbleStore(Arc::clone(&core));
                    let client = GatedClient {
                        entered: Mutex::new(Some(entered_tx)),
                        release: Mutex::new(Some(release_rx)),
                        sent,
                    };
                    send_due(core.lastfm().unwrap().state(), &store, &client, || false).await;
                }
            });
            entered_rx.await.unwrap();

            // Production sign-out waits on `Turn` asynchronously without
            // taking the runtime's single blocking thread.
            let sign_out = tokio::spawn({
                let (core, cli) = (Arc::clone(&h.core), Arc::clone(&h.cli));
                async move { call_async(&core, &cli, "lastfm.signOut", key(0x73)).await }
            });
            // Observe that `signOut` is actually waiting on `Turn::change()`
            // before releasing the batch so the test proves contention.
            tokio::time::timeout(Duration::from_secs(5), async {
                while !h.core.lastfm().unwrap().state().turn.changing() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("sign-out never reached Turn::change");
            // Now let the accepted batch settle on the single blocking thread.
            let _ = release_tx.send(());
            let (scrobbler_done, sign_out_done) =
                tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::join!(scrobbler, sign_out)
                })
                .await
                .expect("sign-out deadlocked against batch settlement on a 1-thread blocking pool");
            scrobbler_done.unwrap();
            assert_eq!(sign_out_done.unwrap().unwrap()["wasSignedIn"], true);
            assert_eq!(sent.load(Ordering::SeqCst), 1);
            assert!(
                h.core
                    .with_stores(|s| s.server().service_session(SERVICE).unwrap())
                    .unwrap()
                    .is_none()
            );
        });
    }

    #[tokio::test]
    async fn sign_in_finish_retains_approved_account_when_persistence_fails() {
        use ritornel_lastfm::fake::FakeLastfm;

        let fake = FakeLastfm::start("someone", Vec::new());
        fake.consume_token_once();
        let clock = Arc::new(SetClock::at(T0));
        // No library created yet, so `keep_session` fails after Last.fm
        // consumes the one-shot token.
        let (core, _scratch) = server_at(&clock, fake.base_url());
        let cli = hello(&core, "cli");

        let started = call_async(&core, &cli, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        let mut finish = key(0x81);
        finish["serviceAuthId"] = started["serviceAuthId"].clone();
        assert_eq!(
            call_async(&core, &cli, "lastfm.signInFinish", finish.clone()).await,
            Err(ErrorCode::Unavailable)
        );
        let get_session_calls = || {
            fake.seen()
                .into_iter()
                .filter(|seen| seen.method.eq_ignore_ascii_case("auth.getSession"))
                .count()
        };
        assert_eq!(get_session_calls(), 1);

        // Once persistence can succeed, retrying finishes without re-exchanging
        // the already-spent token.
        call(&core, &cli, "library.create", key(0x82)).unwrap();
        let mut retry = key(0x83);
        retry["serviceAuthId"] = started["serviceAuthId"].clone();
        let done = call_async(&core, &cli, "lastfm.signInFinish", retry)
            .await
            .unwrap();
        assert_eq!(done["account"], "someone");
        assert_eq!(get_session_calls(), 1);

        // An abandoned `Waiting`/`Approved` sign-in is cleared once a newer
        // sign-in or sign-out commits, so stale entries cannot linger or
        // overwrite a newer session.
        let stale_before_new = call_async(&core, &cli, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        let newer = call_async(&core, &cli, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        fake.approve_after(0);
        let mut finish_newer = key(0x86);
        finish_newer["serviceAuthId"] = newer["serviceAuthId"].clone();
        // Reset fake token consumption so the newer sign-in can complete.
        fake.consume_token_once();
        assert_eq!(
            call_async(&core, &cli, "lastfm.signInFinish", finish_newer)
                .await
                .unwrap()["account"],
            "someone"
        );
        let mut replay_abandoned = key(0x87);
        replay_abandoned["serviceAuthId"] = stale_before_new["serviceAuthId"].clone();
        assert_eq!(
            call_async(&core, &cli, "lastfm.signInFinish", replay_abandoned).await,
            Err(ErrorCode::NotFound)
        );

        let abandoned = call_async(&core, &cli, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        call_async(&core, &cli, "lastfm.signOut", key(0x84))
            .await
            .unwrap();
        let mut stale = key(0x85);
        stale["serviceAuthId"] = abandoned["serviceAuthId"].clone();
        assert_eq!(
            call_async(&core, &cli, "lastfm.signInFinish", stale).await,
            Err(ErrorCode::NotFound)
        );
    }

    #[tokio::test]
    async fn sign_in_finish_waits_for_a_backup() {
        use ritornel_lastfm::fake::FakeLastfm;
        let fake = FakeLastfm::start("someone", Vec::new());
        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch) = server_at(&clock, fake.base_url());
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xc0)).unwrap();
        let started = call_async(&core, &cli, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        let mut finish = key(0x31);
        finish["serviceAuthId"] = started["serviceAuthId"].clone();
        // A backup is taken, on a thread of its own, until it is let go.
        let (taken, taking) = std::sync::mpsc::channel();
        let (go, going) = std::sync::mpsc::channel::<()>();
        let backup = std::thread::spawn({
            let core = Arc::clone(&core);
            move || {
                let _alone = core.backups().unwrap().alone();
                taken.send(()).unwrap();
                going.recv().unwrap();
            }
        });
        taking.recv().unwrap();
        let mut finishing = tokio::spawn({
            let (core, cli) = (Arc::clone(&core), Arc::clone(&cli));
            async move { call_async(&core, &cli, "lastfm.signInFinish", finish).await }
        });
        // Given time to, the account and its session are not kept while a
        // backup is taken. The wait proves only that, and is far longer
        // than keeping them takes.
        let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut finishing);
        let early = early.await;
        go.send(()).unwrap();
        backup.join().unwrap();
        assert!(
            early.is_err(),
            "a sign-in was kept while a backup was taken"
        );
        let done = finishing.await.unwrap().unwrap();
        assert_eq!(done["account"], "someone");
    }

    #[tokio::test]
    async fn sign_in_finish_replays_its_receipt_after_a_restart() {
        use ritornel_lastfm::fake::FakeLastfm;
        let fake = FakeLastfm::start("someone", Vec::new());
        let clock = Arc::new(SetClock::at(T0));
        let scratch = Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store =
            Arc::new(ServerStore::open_in_memory(clock.clone(), Arc::new(OsEntropy)).unwrap());
        let core = core_on(&clock, &dir, Arc::clone(&store), fake.base_url());
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xc0)).unwrap();
        let finish = async |core: &Arc<Core>, cli: &Arc<Session>| {
            let started = call_async(core, cli, "lastfm.signInStart", json!({}))
                .await
                .unwrap();
            let mut finish = key(0x31);
            finish["serviceAuthId"] = started["serviceAuthId"].clone();
            (
                call_async(core, cli, "lastfm.signInFinish", finish.clone()).await,
                finish,
            )
        };
        let (done, finished) = finish(&core, &cli).await;
        assert_eq!(done.unwrap()["account"], "someone");
        let exchanged = || {
            fake.seen()
                .into_iter()
                .filter(|seen| seen.method.eq_ignore_ascii_case("auth.getSession"))
                .count()
        };
        assert_eq!(exchanged(), 1);
        // Its key again, for another sign-in, is refused, and signs nothing
        // in.
        let (other, _) = finish(&core, &cli).await;
        assert_eq!(other, Err(ErrorCode::IdempotencyMismatch));
        assert_eq!(exchanged(), 1);
        // Sent again to the server started again, it is answered as it was.
        drop(cli);
        drop(core);
        let restarted = core_on(&clock, &dir, store, fake.base_url());
        let cli = hello(&restarted, "cli");
        let again = call_async(&restarted, &cli, "lastfm.signInFinish", finished).await;
        let done = json!({
            "commandId": CommandId::from(ritornel_contract::Id::from_bytes([0x31; 16])),
            "status": "done",
            "account": "someone",
        });
        assert_eq!(again.unwrap(), done);
        assert_eq!(exchanged(), 1);
    }

    #[tokio::test]
    async fn sign_in_finished_again_by_another_command_keeps_its_receipt() {
        use ritornel_lastfm::fake::FakeLastfm;
        let fake = FakeLastfm::start("someone", Vec::new());
        let clock = Arc::new(SetClock::at(T0));
        let scratch = Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store =
            Arc::new(ServerStore::open_in_memory(clock.clone(), Arc::new(OsEntropy)).unwrap());
        let core = core_on(&clock, &dir, Arc::clone(&store), fake.base_url());
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xc0)).unwrap();
        let started = call_async(&core, &cli, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        let finish = |byte: u8, started: &Value| {
            let mut finish = key(byte);
            finish["serviceAuthId"] = started["serviceAuthId"].clone();
            finish
        };
        // One command finishes the sign-in, and another finishes it again:
        // the second is answered from what the first kept.
        call_async(&core, &cli, "lastfm.signInFinish", finish(0x41, &started))
            .await
            .unwrap();
        let again = call_async(&core, &cli, "lastfm.signInFinish", finish(0x42, &started))
            .await
            .unwrap();
        assert_eq!(again["account"], "someone");
        // Started again, the server answers the second as it did, and
        // refuses its key for another sign-in.
        drop(cli);
        drop(core);
        let restarted = core_on(&clock, &dir, store, fake.base_url());
        let cli = hello(&restarted, "cli");
        let replayed = call_async(
            &restarted,
            &cli,
            "lastfm.signInFinish",
            finish(0x42, &started),
        )
        .await
        .unwrap();
        assert_eq!(replayed["account"], "someone");
        let other = call_async(&restarted, &cli, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        assert_eq!(
            call_async(
                &restarted,
                &cli,
                "lastfm.signInFinish",
                finish(0x42, &other)
            )
            .await,
            Err(ErrorCode::IdempotencyMismatch)
        );
    }

    /// Two `lastfm.signInFinish` commands with one ID and other requests,
    /// and a server with a library, for `keep_session`.
    fn reused_sign_in_key(
        byte: u8,
    ) -> (
        Arc<Core>,
        Scratch,
        Arc<ServerStore>,
        [ritornel_engine::Command; 2],
    ) {
        use ritornel_engine::{Command, Fingerprint};
        let clock = Arc::new(SetClock::at(T0));
        let scratch = Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store =
            Arc::new(ServerStore::open_in_memory(clock.clone(), Arc::new(OsEntropy)).unwrap());
        let core = core_on(
            &clock,
            &dir,
            Arc::clone(&store),
            "http://127.0.0.1:9/2.0/".to_owned(),
        );
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0xc0)).unwrap();
        let id = ritornel_contract::Id::from_bytes([byte; 16]);
        let command = |request: &[u8]| Command {
            id,
            fingerprint: Fingerprint::of("lastfm.signInFinish", request),
        };
        (core, scratch, store, [command(b"a"), command(b"b")])
    }

    fn approved(name: &str) -> ritornel_lastfm::Account {
        ritornel_lastfm::Account {
            name: name.to_owned(),
            key: ritornel_lastfm::SessionKey::new("k"),
            subscriber: false,
        }
    }

    /// The accounts and history endpoints in the library.
    fn accounts(library: &LibraryStore) -> (i64, i64) {
        library
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT (SELECT count(*) FROM service_account),
                            (SELECT count(*) FROM history_endpoint)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .unwrap()
    }

    fn library_of(core: &Core) -> Arc<LibraryStore> {
        core.with_stores(|stores| core.library_in(stores))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn sign_in_finish_refused_by_its_receipt_keeps_no_session() {
        let (core, _scratch, store, [other, this]) = reused_sign_in_key(0x43);
        let library = library_of(&core);
        // Another call with this ID kept its receipt while this one waited
        // on Last.fm.
        store
            .keep_result(other, "lastfm.signInFinish", "\"someone\"".to_owned())
            .unwrap();
        let kept = keep_session(&store, &library, &approved("someone"), None, this);
        assert!(
            matches!(kept, Err(ritornel_engine::Error::CommandMismatch { .. })),
            "{kept:?}"
        );
        assert!(store.service_session(SERVICE).unwrap().is_none());
        assert_eq!(
            store.stored_result(other).unwrap().as_deref(),
            Some("\"someone\"")
        );
    }

    #[test]
    fn sign_in_finish_refused_after_its_account_keeps_no_session() {
        use std::sync::{Mutex, mpsc};
        let (core, _scratch, store, [other, this]) = reused_sign_in_key(0x44);
        let library = library_of(&core);
        // Once this call has written its account, another with this ID keeps
        // its receipt. `server.db` is not held across the account's write, so
        // that receipt is kept at once.
        let (competed_tx, competed) = mpsc::channel();
        let competing = Mutex::new(Some((Arc::clone(&store), competed_tx)));
        library.on_commit(Arc::new(move |committed| {
            let Some((store, competed_tx)) = competing
                .lock()
                .unwrap()
                .take_if(|_| committed.method == "history.addAccount")
            else {
                return;
            };
            let (kept_tx, kept) = mpsc::channel();
            std::thread::spawn(move || {
                let result = store.keep_result(other, "lastfm.signInFinish", "\"else\"".into());
                let _ = kept_tx.send(result);
            });
            // A minute is a backstop: held across this write, `server.db`
            // would keep the receipt from being kept until this returns.
            let result = kept
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("the receipt waited for server.db, held across the account's write");
            competed_tx.send(result).unwrap();
        }));
        let kept = keep_session(&store, &library, &approved("someone"), None, this);
        let competed = competed
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the account's write never committed, or its hook never kept the receipt");
        assert!(competed.is_ok(), "{competed:?}");
        // This call is refused, and keeps neither a session nor a receipt:
        // the account it wrote is left signed out.
        assert!(
            matches!(kept, Err(ritornel_engine::Error::CommandMismatch { .. })),
            "{kept:?}"
        );
        assert!(store.service_session(SERVICE).unwrap().is_none());
        assert_eq!(
            store.stored_result(other).unwrap().as_deref(),
            Some("\"else\"")
        );
        assert_eq!(accounts(&library).0, 1);
    }

    #[tokio::test]
    async fn in_flight_sign_in_finish_cannot_undo_a_completed_sign_out() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        use ritornel_lastfm::fake::{SESSION_KEY, TOKEN};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let responder = std::thread::spawn(move || {
            // Request 1: auth.getToken -> immediate token reply.
            let (mut s1, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s1.read(&mut buf);
            let token_body = format!(r#"{{"token":"{TOKEN}"}}"#);
            let _ = write!(
                s1,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{token_body}",
                token_body.len()
            );
            let _ = s1.flush();

            // Request 2: auth.getSession -> hold reply until sign-out commits.
            let (mut s2, _) = listener.accept().unwrap();
            let _ = s2.read(&mut buf);
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            let session_body = format!(
                r#"{{"session":{{"name":"someone","key":"{SESSION_KEY}","subscriber":0}}}}"#
            );
            let _ = write!(
                s2,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{session_body}",
                session_body.len()
            );
            let _ = s2.flush();
        });

        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch) = server_at(&clock, format!("http://{addr}/2.0/"));
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0x94)).unwrap();
        // Server starts signed in as an existing account; a second sign-in is
        // in flight when sign-out commits.
        sign_in(&core);

        let started = call_async(&core, &cli, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        let mut finish = key(0x95);
        finish["serviceAuthId"] = started["serviceAuthId"].clone();
        let in_flight = tokio::spawn({
            let (core, cli) = (Arc::clone(&core), Arc::clone(&cli));
            async move { call_async(&core, &cli, "lastfm.signInFinish", finish).await }
        });
        entered_rx.await.unwrap();

        // Sign out while the old sign-in HTTP exchange is still in flight.
        let signed_out = call_async(&core, &cli, "lastfm.signOut", key(0x96))
            .await
            .unwrap();
        assert_eq!(signed_out["wasSignedIn"], true);

        // Release the delayed HTTP approval: the stale finish must be refused
        // and leave the server signed out.
        let _ = release_tx.send(());
        assert_eq!(in_flight.await.unwrap(), Err(ErrorCode::NotFound));
        responder.join().unwrap();
        assert!(
            core.with_stores(|stores| stores.server().service_session(SERVICE).unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn sign_in_finish_dropped_by_its_key_reused_is_refused_as_reused() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        use ritornel_lastfm::fake::{SESSION_KEY, TOKEN};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let responder = std::thread::spawn(move || {
            let answer = |mut stream: TcpStream, body: &str| {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.flush();
            };
            let next = || {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0u8; 1024]);
                stream
            };
            let token = format!(r#"{{"token":"{TOKEN}"}}"#);
            let session = format!(
                r#"{{"session":{{"name":"someone","key":"{SESSION_KEY}","subscriber":0}}}}"#
            );
            // Two sign-ins start.
            answer(next(), &token);
            answer(next(), &token);
            // The first finish waits on Last.fm while the second finishes.
            let waiting = next();
            let _ = entered_tx.send(());
            answer(next(), &session);
            let _ = release_rx.recv();
            answer(waiting, &session);
        });

        let clock = Arc::new(SetClock::at(T0));
        let (core, _scratch) = server_at(&clock, format!("http://{addr}/2.0/"));
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(0x97)).unwrap();
        let mut finish = Vec::new();
        for _ in 0..2 {
            let started = call_async(&core, &cli, "lastfm.signInStart", json!({}))
                .await
                .unwrap();
            let mut params = key(0x98);
            params["serviceAuthId"] = started["serviceAuthId"].clone();
            finish.push(params);
        }
        let dropped = tokio::spawn({
            let (core, cli, params) = (Arc::clone(&core), Arc::clone(&cli), finish[0].clone());
            async move { call_async(&core, &cli, "lastfm.signInFinish", params).await }
        });
        entered_rx.await.unwrap();
        // The same key finishes the other sign-in, which drops this one.
        let finished = call_async(&core, &cli, "lastfm.signInFinish", finish[1].clone())
            .await
            .unwrap();
        assert_eq!(finished["account"], "someone");
        let _ = release_tx.send(());
        assert_eq!(dropped.await.unwrap(), Err(ErrorCode::IdempotencyMismatch));
        responder.join().unwrap();
    }

    #[tokio::test]
    async fn sync_network_error_during_shutdown_or_cancellation_does_not_mark_failed() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};

        use ritornel_contract::Id;
        use ritornel_engine::{Command, Fingerprint};

        for cancel_instead_of_shutdown in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let clock = Arc::new(SetClock::at(T0));
            let (core, _scratch) = server_at(&clock, format!("http://{addr}/2.0/"));
            let cli = hello(&core, "cli");
            call(&core, &cli, "library.create", key(0x90)).unwrap();
            sign_in(&core);
            set_zone(&core, &cli);
            call(&core, &cli, "lastfm.sync", key(0x91)).unwrap();
            let job = core
                .with_stores(|stores| stores.server().claim_job(Id::from_bytes([0x92; 16])))
                .unwrap()
                .unwrap()
                .unwrap();
            let public_id = job.public_id;
            let shutdown = Arc::new(AtomicBool::new(false));
            let server_core = Arc::clone(&core);
            let server_shutdown = Arc::clone(&shutdown);
            // Accept the initial history request, flip shutdown/cancel, then
            // return a non-retryable Last.fm error so `scrobl` fails at once.
            let responder = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf);
                    if cancel_instead_of_shutdown {
                        server_core
                            .with_stores(|stores| {
                                stores
                                    .server()
                                    .cancel_job(
                                        Command {
                                            id: Id::from_bytes([0x93; 16]),
                                            fingerprint: Fingerprint::of("jobs.cancel", b"{}"),
                                        },
                                        "jobs.cancel",
                                        public_id,
                                    )
                                    .unwrap()
                                    .unwrap()
                            })
                            .unwrap();
                    } else {
                        server_shutdown.store(true, Ordering::SeqCst);
                    }
                    let body = r#"{"error":10,"message":"Invalid API key"}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.flush();
                }
            });

            crate::lastfm::run_sync(&core, job, &shutdown).await;
            responder.join().unwrap();

            let ended = core
                .with_stores(|stores| stores.server().job(public_id).unwrap().unwrap())
                .unwrap();
            let expected = if cancel_instead_of_shutdown {
                JobState::Canceled
            } else {
                JobState::Running
            };
            assert_eq!(ended.state, expected, "job error: {:?}", ended.error);
        }
    }
}

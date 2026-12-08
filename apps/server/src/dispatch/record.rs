//! Whether the listening record is advancing, for `server.status`, and
//! `health.dismiss`. Music can go on while the record stops: a disk that is
//! full fails a listen's save, a scrobble can end unanswered, an import can
//! fail. Each is said here, with since when, until it is put right. A
//! scrobble that ended unanswered is put right when an import brings it
//! back; one that does not come back, or that was never sent, is said
//! until it is dismissed. What cannot be read is said too, and never taken
//! for a record that advances.

use std::collections::BTreeMap;

use ritornel_contract::{
    DismissParams, Dismissed, HealthProblem, HealthProblemKind, HealthReport, Id, Receipt, RpcError,
};
use ritornel_engine::{
    Dismissal, Failing, dismiss_record, failing_deliveries, failing_jobs, record_dismissal,
    session_refused,
};
use tracing::{info, warn};

use super::{Core, Stores, lock};

/// What the record's sign knows only while the server runs.
#[derive(Debug, Default)]
pub(crate) struct Signs {
    /// The players that cannot save a listen: since when, and why.
    unsaved: BTreeMap<Id, (i64, String)>,
    /// Since when what would say whether the record advances has failed
    /// to read, while it does.
    unreadable_since: Option<i64>,
}

/// The service whose imports and scrobbles are looked at.
const SERVICE: &str = "lastfm";

/// What one source says: what is wrong, which is added to the problems,
/// or why it could not be read, which is added to `unread`.
fn add(
    problems: &mut Vec<HealthProblem>,
    unread: &mut Vec<String>,
    kind: HealthProblemKind,
    found: Result<Option<Failing>, String>,
    dismissable: bool,
) {
    match found {
        Ok(Some(failing)) => problems.push(HealthProblem {
            failed: matches!(
                kind,
                HealthProblemKind::CaptureUnsaved
                    | HealthProblemKind::ScrobblesRefused
                    | HealthProblemKind::ImportFailed
            ),
            kind,
            began_at_ms: failing.since_ms,
            count: failing.count,
            detail: failing.detail,
            dismissable,
        }),
        Ok(None) => {}
        Err(error) => {
            warn!(%error, %kind, "what stops the record could not be read");
            if !unread.contains(&error) {
                unread.push(error);
            }
        }
    }
}

/// One problem for all that could not be read: whether the record
/// advances is not known. None when everything was read.
fn unreadable(unread: &[String], since: i64) -> Option<HealthProblem> {
    (!unread.is_empty()).then(|| HealthProblem {
        kind: HealthProblemKind::Unreadable,
        began_at_ms: since,
        count: 1,
        detail: Some(unread.join("; ")),
        dismissable: false,
        failed: true,
    })
}

impl Core {
    /// The player saved what it had to, or had nothing to save.
    pub(crate) fn listen_saved(&self, player: Id) {
        if lock(&self.signs).unsaved.remove(&player).is_some() {
            info!(%player, "the player saves its listens again");
        }
    }

    /// The player could not save the listen it is recording. It tries
    /// again at its next tick; until one works, the record has stopped.
    pub(crate) fn listen_unsaved(&self, player: Id, detail: String) {
        let now_ms = self.clock.now_ms();
        let mut signs = lock(&self.signs);
        let before = signs.unsaved.get(&player).map(|(since, _)| *since);
        if before.is_none() {
            warn!(%player, error = %detail, "the player cannot save its listens; it tries again");
        }
        signs
            .unsaved
            .insert(player, (before.unwrap_or(now_ms), detail));
    }

    /// What stops the record now, oldest first.
    pub(super) fn record_status(&self, stores: &Stores) -> HealthReport {
        let now_ms = self.clock.now_ms();
        let (mut problems, mut unread) = (Vec::new(), Vec::new());
        let unsaved = {
            let signs = lock(&self.signs);
            let count = signs.unsaved.len() as u64;
            let oldest = signs.unsaved.values().min_by_key(|(since, _)| *since);
            oldest
                .cloned()
                .map(|(since, detail)| (since, detail, count))
        };
        add(
            &mut problems,
            &mut unread,
            HealthProblemKind::CaptureUnsaved,
            Ok(unsaved.map(|(since_ms, detail, count)| Failing {
                since_ms,
                count,
                detail: Some(detail),
            })),
            false,
        );
        let server = stores.server();
        let text = |error: ritornel_engine::Error| error.to_string();
        add(
            &mut problems,
            &mut unread,
            HealthProblemKind::CapturesUndelivered,
            failing_deliveries(server).map_err(text),
            false,
        );
        // The account signed in now: its imports and its refusals are the
        // ones there is to put right.
        let signed_in = server
            .service_session(SERVICE)
            .map_err(text)
            .map(|session| {
                session.map(|session| {
                    let scrobbling = session.scrobble_from_ms.is_some() && !session.sign_in_again;
                    (session.account_name, scrobbling)
                })
            });
        let imports = signed_in.clone().and_then(|account| {
            account.map_or(Ok(None), |(account, _)| {
                failing_jobs(server, crate::lastfm::SYNC_JOB, &account.to_lowercase()).map_err(text)
            })
        });
        add(
            &mut problems,
            &mut unread,
            HealthProblemKind::ImportFailed,
            imports,
            false,
        );
        add(
            &mut problems,
            &mut unread,
            HealthProblemKind::SignInNeeded,
            session_refused(server, SERVICE)
                .map(|since| {
                    since.map(|since_ms| Failing {
                        since_ms,
                        count: 1,
                        detail: None,
                    })
                })
                .map_err(text),
            false,
        );
        let library = stores
            .library
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(library) = library.as_ref() {
            let lost = record_dismissal(server)
                .map_err(text)
                .map(|dismissal| dismissal.map_or(i64::MIN, |held| held.through_revision))
                .and_then(|after| {
                    let (account, scrobbling) = signed_in.clone()?.unzip();
                    library
                        .history()
                        .lost_scrobbles(after, account.as_deref(), scrobbling.unwrap_or(false))
                        .map_err(text)
                });
            match lost {
                Ok(lost) => {
                    add(
                        &mut problems,
                        &mut unread,
                        HealthProblemKind::ScrobblesUnknown,
                        Ok(lost.unknown),
                        true,
                    );
                    add(
                        &mut problems,
                        &mut unread,
                        HealthProblemKind::ScrobblesWithdrawn,
                        Ok(lost.withdrawn),
                        true,
                    );
                    add(
                        &mut problems,
                        &mut unread,
                        HealthProblemKind::ScrobblesRefused,
                        Ok(lost.refused),
                        true,
                    );
                }
                Err(error) => add(
                    &mut problems,
                    &mut unread,
                    HealthProblemKind::ScrobblesUnknown,
                    Err(error),
                    true,
                ),
            }
        }
        // Since when, held from the first read that failed until one works.
        let since = {
            let mut signs = lock(&self.signs);
            signs.unreadable_since = if unread.is_empty() {
                None
            } else {
                Some(signs.unreadable_since.unwrap_or(now_ms))
            };
            signs.unreadable_since.unwrap_or(now_ms)
        };
        problems.extend(unreadable(&unread, since));
        problems.sort_by_key(|problem| problem.began_at_ms);
        // What no one can act on is not a warning: it is said as a note,
        // and does not stop the record.
        let (notes, problems) = problems.into_iter().partition(|problem| {
            matches!(
                problem.kind,
                HealthProblemKind::ScrobblesUnknown | HealthProblemKind::ScrobblesWithdrawn
            )
        });
        HealthReport { problems, notes }
    }

    /// `health.dismiss`: the scrobbles that ended unknown, withdrawn or refused by
    /// the library's revision now are set aside. The same command again
    /// changes nothing, so a retry hides nothing that ended since, and the
    /// receipt is made and not stored.
    pub(super) fn record_dismiss(
        &self,
        stores: &Stores,
        params: &DismissParams,
    ) -> Result<Dismissed, RpcError> {
        // With no library there is no scrobble to set aside, and the
        // dismissal changes nothing.
        let revision = stores
            .library
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|library| library.meta().map(|meta| meta.revision))
            .transpose()
            .map_err(crate::Error::Library)
            .map_err(super::failed)?;
        if let Some(revision) = revision {
            dismiss_record(
                stores.server(),
                Dismissal {
                    through_revision: revision,
                    command: params.command_id.into(),
                },
            )
            .map_err(crate::Error::Store)
            .map_err(super::failed)?;
            info!(
                revision,
                "the scrobbles that ended unknown, withdrawn or refused so far are dismissed"
            );
        }
        Ok(Dismissed {
            receipt: Receipt::done(params.command_id, None),
            record: self.record_status(stores),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_cannot_be_read_is_said_once_and_never_taken_for_a_record_that_advances() {
        let (mut problems, mut unread) = (Vec::new(), Vec::new());
        add(
            &mut problems,
            &mut unread,
            HealthProblemKind::ImportFailed,
            Ok(None),
            false,
        );
        assert!(unreadable(&unread, 5).is_none());
        for kind in [
            HealthProblemKind::CapturesUndelivered,
            HealthProblemKind::ImportFailed,
        ] {
            add(
                &mut problems,
                &mut unread,
                kind,
                Err("disk I/O error".to_owned()),
                false,
            );
        }
        assert!(problems.is_empty());
        assert_eq!(
            unreadable(&unread, 5),
            Some(HealthProblem {
                kind: HealthProblemKind::Unreadable,
                began_at_ms: 5,
                count: 1,
                detail: Some("disk I/O error".to_owned()),
                dismissable: false,
                failed: true,
            })
        );
    }
}

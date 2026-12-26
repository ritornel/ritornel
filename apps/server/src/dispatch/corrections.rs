//! The corrections calls: the disc layouts, the library's settings, whose
//! one setting is the switch that lets it be asked about at MusicBrainz,
//! the lookup of one album, the proposals and their previews, and the
//! answers: a yes, a no, a keep-apart and an undo, and the ledger of them.
//! See docs/internals/corrections.md.

use std::sync::Arc;

use ritornel_contract::methods::{
    CurationApply, CurationLookup, LibraryEditMetadata, LibrarySetSettings, Method,
};
use ritornel_contract::{
    AnswerGot, AnswerList, AnswerParams, AnswerWritten, Answered, AnswersParams, CommandId,
    ConfirmParams, CurationApplyParams, CurationList, DeclineParams, DiscList, DiscLookup,
    DiscsParams, EditMetadataParams, ErrorCode, ErrorReason, Id, KeepApartParams, LibrarySettings,
    LibrarySettingsSet, LookupDone, LookupOutcome, LookupParams, MetadataTarget, PreviewParams,
    PreviewShown, ProposalGetParams, ProposalGot, Receipt, ReceiptStatus, RpcError, SetBy,
    SetLibrarySettingsParams, Setting, UndoParams,
};
use ritornel_engine::identification::Policy;
use ritornel_engine::{Asked, Command, EntityKind, KeptReply, WriteRequest, reads_as_disc_reply};
#[cfg(feature = "musicbrainz")]
use ritornel_musicbrainz::MusicBrainz;
use ritornel_source::{Catalogue, Priority};

use super::playback::refused;
use super::{Core, Stores, command_write, fingerprint, lock, revision};
use crate::MusicBrainzServer;
use crate::identifying::Online;
use crate::session::Session;

/// The library's settings, from whether a call let it be asked about.
fn settings(lookups: Option<bool>) -> LibrarySettings {
    LibrarySettings {
        lookups: Setting {
            value: lookups == Some(true),
            set_by: if lookups.is_some() {
                SetBy::Call
            } else {
                SetBy::Default
            },
        },
    }
}

/// All MusicBrainz trait handles built over one shared rate-limited client.
pub(crate) struct MbClientSet {
    pub(crate) catalogue: Arc<dyn Catalogue>,
    pub(crate) online: Online,
    #[cfg(feature = "discs")]
    pub(crate) disc_source: Arc<dyn ritornel_source::DiscSource>,
    #[cfg(feature = "discs")]
    pub(crate) release_details: Arc<dyn ritornel_source::ReleaseDetailsSource>,
}

/// Builds all MusicBrainz trait handles over one shared client.
#[cfg(feature = "musicbrainz")]
pub(crate) fn musicbrainz_services(
    server: &MusicBrainzServer,
    policy: Arc<Policy>,
) -> Option<MbClientSet> {
    match MusicBrainz::new(server) {
        Ok(musicbrainz) => {
            let mb = Arc::new(musicbrainz);
            let online = Online::new(mb.clone(), mb.clone(), policy);
            Some(MbClientSet {
                catalogue: mb.clone(),
                online,
                #[cfg(feature = "discs")]
                disc_source: mb.clone(),
                #[cfg(feature = "discs")]
                release_details: mb,
            })
        }
        Err(error) => {
            tracing::warn!(%error, "MusicBrainz cannot be asked");
            None
        }
    }
}

/// Builds no MusicBrainz services when built without `musicbrainz`.
#[cfg(not(feature = "musicbrainz"))]
pub(crate) fn musicbrainz_services(_: &MusicBrainzServer, _: Arc<Policy>) -> Option<MbClientSet> {
    None
}

/// The catalogue this build asks, and what it identifies albums by:
/// MusicBrainz, when it is built in, for both.
#[cfg(all(test, feature = "musicbrainz"))]
pub(crate) fn catalogue(
    server: &MusicBrainzServer,
    policy: Arc<Policy>,
) -> Option<(Arc<dyn Catalogue>, Online)> {
    match MusicBrainz::new(server) {
        Ok(musicbrainz) => Some(services_over(musicbrainz, policy)),
        Err(error) => {
            tracing::warn!(%error, "MusicBrainz cannot be asked");
            None
        }
    }
}

/// The two services that ask through this client: the catalogue for what a
/// listener looks up, and what identifies albums. This is the one place that
/// makes them, so that its pace and its rests hold for all that is asked.
#[cfg(all(any(test, feature = "invent"), feature = "musicbrainz"))]
pub(crate) fn services_over(
    musicbrainz: MusicBrainz,
    policy: Arc<Policy>,
) -> (Arc<dyn Catalogue>, Online) {
    let musicbrainz = Arc::new(musicbrainz);
    let online = Online::new(musicbrainz.clone(), musicbrainz.clone(), policy);
    (musicbrainz, online)
}

/// The catalogue this build asks: none, in a build without MusicBrainz.
#[cfg(all(
    test,
    not(feature = "musicbrainz"),
    any(feature = "discogs", feature = "discs")
))]
pub(crate) fn catalogue(
    _: &MusicBrainzServer,
    _: Arc<Policy>,
) -> Option<(Arc<dyn Catalogue>, Online)> {
    None
}

/// What needs MusicBrainz is refused so while the settings turn it off.
pub(super) fn musicbrainz_off() -> RpcError {
    RpcError::new(
        ErrorCode::Unavailable,
        "MusicBrainz is off for this server: `musicbrainz` under `[lookups]` in its config.toml \
         turns it on again",
    )
    .with_reason(ErrorReason::LookupsOff)
}

/// An answer's result, as it is stored and answered with.
fn answered(
    key: Id,
    rev: i64,
    answers: impl Iterator<Item = AnswerWritten>,
    moved: bool,
) -> String {
    let done = Answered {
        receipt: Receipt::done(key.into(), Some(revision(rev))),
        answers: answers.collect(),
        moved,
    };
    serde_json::to_string(&done).unwrap_or_default()
}

/// Decodes a stored `Answered` receipt and downgrades the live response status
/// to `Accepted` when background catalog projection has not yet caught up.
fn answered_response(
    method: &str,
    written: ritornel_engine::ProjectedWrite,
) -> Result<Answered, RpcError> {
    let mut reply: Answered = stored(method, &written.written.result_json)?;
    if !written.projected {
        tracing::warn!(
            method,
            catalog_revision = written.written.catalog_revision,
            projected_catalog_revision = written.projected_catalog_revision,
            "curation write committed while catalog projection is still pending"
        );
        reply.receipt.status = ReceiptStatus::Accepted;
    }
    Ok(reply)
}

/// A metadata edit's receipt: `accepted` while the catalog has yet to show
/// it, as an answer's is.
fn edit_receipt(command_id: CommandId, projected: &ritornel_engine::ProjectedWrite) -> Receipt {
    let receipt = if projected.projected {
        Receipt::done
    } else {
        Receipt::accepted
    };
    Receipt {
        catalog_revision: Some(revision(projected.written.catalog_revision)),
        projected: Some(projected.projected),
        ..receipt(command_id, Some(revision(projected.written.revision)))
    }
}

/// An answer refused: a proposal changed since it was shown is stale.
fn answer_refused(error: ritornel_engine::Error) -> RpcError {
    match error {
        ritornel_engine::Error::PlanStale => RpcError::new(
            ErrorCode::PlanStale,
            "the proposal has changed since it was shown: read it again",
        ),
        other => refused(other),
    }
}

pub(super) fn stored<T: serde::de::DeserializeOwned>(
    method: &str,
    json: &str,
) -> Result<T, RpcError> {
    serde_json::from_str(json).map_err(|error| {
        RpcError::new(
            ErrorCode::Internal,
            format!("the stored result of {method} could not be read: {error}"),
        )
    })
}

impl Core {
    /// `curation.discs`: the disc layouts the sidecars give.
    pub(super) fn corrections_discs(
        &self,
        stores: &Stores,
        params: &DiscsParams,
    ) -> Result<DiscList, RpcError> {
        self.library(stores, |library| {
            library.discs(params).map_err(answer_refused)
        })
    }

    /// `curation.list`.
    pub(super) fn curation_list(&self, stores: &Stores) -> Result<CurationList, RpcError> {
        self.library(stores, |library| {
            library.curation_list().map_err(answer_refused)
        })
    }

    /// `curation.apply`: one answer, in one write.
    pub(super) fn curation_apply(
        &self,
        stores: &Stores,
        session: &Session,
        apply: &CurationApplyParams,
    ) -> Result<Answered, RpcError> {
        match apply {
            CurationApplyParams::Confirm(p) => self.corrections_confirm(stores, session, apply, p),
            CurationApplyParams::Undo(p) => self.corrections_undo(stores, session, apply, p),
            CurationApplyParams::Decline(p) => self.corrections_decline(stores, session, apply, p),
            CurationApplyParams::KeepApart(p) => {
                self.corrections_keep_apart(stores, session, apply, p)
            }
        }
    }

    /// `curation.get`.
    pub(super) fn corrections_get(
        &self,
        stores: &Stores,
        params: &ProposalGetParams,
    ) -> Result<ProposalGot, RpcError> {
        self.library(stores, |library| {
            let (revision, proposal) = library
                .proposal(params.proposal_id.into())
                .map_err(answer_refused)?;
            Ok(ProposalGot {
                library_revision: revision,
                proposal,
            })
        })
    }

    /// `curation.preview`: read-only.
    pub(super) fn corrections_preview(
        &self,
        stores: &Stores,
        params: &PreviewParams,
    ) -> Result<PreviewShown, RpcError> {
        match (
            params.choices.is_empty(),
            params.undo_decision_ids.is_empty(),
        ) {
            (true, true) => Err(RpcError::new(
                ErrorCode::Invalid,
                "name at least one proposal, or answers to undo",
            )),
            (false, false) => Err(RpcError::new(
                ErrorCode::Invalid,
                "preview choices or an undo, not both",
            )),
            (false, true) => self.library(stores, |library| {
                library.preview(&params.choices).map_err(answer_refused)
            }),
            (true, false) => self.library(stores, |library| {
                library
                    .preview_undo(
                        &params
                            .undo_decision_ids
                            .iter()
                            .map(|&id| id.into())
                            .collect::<Vec<_>>(),
                    )
                    .map_err(answer_refused)
            }),
        }
    }

    /// A yes, an undo or a keep-apart works the catalog out again, so a fresh
    /// write waits for a scan that is running: one between two of its batches
    /// has read files it has not yet judged as moved, missing or replaced.
    /// Retries of an already-committed command still replay their stored
    /// receipt (or report `idempotency_mismatch`) without waking catalog
    /// projection mid-scan.
    fn replay_or_require_no_scan(
        &self,
        stores: &Stores,
        request: &WriteRequest,
    ) -> Result<Option<Answered>, RpcError> {
        if !stores.server.running("scan").map_err(refused)? {
            return Ok(None);
        }
        let replayed = self.library(stores, |library| {
            library
                .replayed_curation_now(request)
                .map_err(answer_refused)
        })?;
        match replayed {
            Some(written) => Ok(Some(answered_response(CurationApply::NAME, written)?)),
            None => Err(RpcError::new(
                ErrorCode::Unavailable,
                "a scan is running: answer once it has finished",
            )
            .with_reason(ErrorReason::ScanRunning)),
        }
    }

    /// A `curation.apply` that confirms: yes to proposals, in one write.
    fn corrections_confirm(
        &self,
        stores: &Stores,
        session: &Session,
        apply: &CurationApplyParams,
        params: &ConfirmParams,
    ) -> Result<Answered, RpcError> {
        let key = params.command_id;
        let request = command_write::<CurationApply>(key, apply, session)?;
        // No scan is claimed from this check to the end of the write.
        let _answering = lock(&self.answering);
        if let Some(replayed) = self.replay_or_require_no_scan(stores, &request)? {
            return Ok(replayed);
        }
        let confirmations = params.answers.clone();
        let written = self.library(stores, |library| {
            library
                .confirm(request, confirmations, move |rev, answers, moved| {
                    answered(
                        key.into(),
                        rev,
                        answers.into_iter().map(|(answer, proposal)| AnswerWritten {
                            decision_id: answer.into(),
                            proposal_id: Some(proposal.into()),
                            undoes_decision_id: None,
                        }),
                        moved,
                    )
                })
                .map_err(answer_refused)
        })?;
        answered_response(CurationApply::NAME, written)
    }

    /// A `curation.apply` that undoes answers, in one write.
    fn corrections_undo(
        &self,
        stores: &Stores,
        session: &Session,
        apply: &CurationApplyParams,
        params: &UndoParams,
    ) -> Result<Answered, RpcError> {
        let key = params.command_id;
        let request = command_write::<CurationApply>(key, apply, session)?;
        // No scan is claimed from this check to the end of the write.
        let _answering = lock(&self.answering);
        if let Some(replayed) = self.replay_or_require_no_scan(stores, &request)? {
            return Ok(replayed);
        }
        let answers = params
            .decision_ids
            .iter()
            .map(|&id| id.into())
            .collect::<Vec<_>>();
        let written = self.library(stores, |library| {
            library
                .undo(request, answers, move |rev, undone, moved| {
                    answered(
                        key.into(),
                        rev,
                        undone.into_iter().map(|(answer, undoes)| AnswerWritten {
                            decision_id: answer.into(),
                            proposal_id: None,
                            undoes_decision_id: Some(undoes.into()),
                        }),
                        moved,
                    )
                })
                .map_err(answer_refused)
        })?;
        answered_response(CurationApply::NAME, written)
    }

    /// A `curation.apply` that declines: not this candidate, or ask no more, in one
    /// write.
    fn corrections_decline(
        &self,
        stores: &Stores,
        session: &Session,
        apply: &CurationApplyParams,
        params: &DeclineParams,
    ) -> Result<Answered, RpcError> {
        let key = params.command_id;
        let request = command_write::<CurationApply>(key, apply, session)?;
        let params = params.clone();
        let written = self.library(stores, |library| {
            library
                .decline(request, params, move |rev, said, moved| {
                    answered(
                        key.into(),
                        rev,
                        said.into_iter().map(|(answer, proposal)| AnswerWritten {
                            decision_id: answer.into(),
                            proposal_id: Some(proposal.into()),
                            undoes_decision_id: None,
                        }),
                        moved,
                    )
                })
                .map_err(answer_refused)
        })?;
        stored(CurationApply::NAME, &written.result_json)
    }

    /// A `curation.apply` that keeps apart: two albums never one, in one write.
    fn corrections_keep_apart(
        &self,
        stores: &Stores,
        session: &Session,
        apply: &CurationApplyParams,
        params: &KeepApartParams,
    ) -> Result<Answered, RpcError> {
        let key = params.command_id;
        let request = command_write::<CurationApply>(key, apply, session)?;
        // No scan is claimed from this check to the end of the write.
        let _answering = lock(&self.answering);
        if let Some(replayed) = self.replay_or_require_no_scan(stores, &request)? {
            return Ok(replayed);
        }
        let releases = params
            .release_ids
            .iter()
            .map(|&id| id.into())
            .collect::<Vec<_>>();
        let written = self.library(stores, |library| {
            library
                .keep_apart(request, releases, move |rev, answer, moved| {
                    answered(
                        key.into(),
                        rev,
                        std::iter::once(AnswerWritten {
                            decision_id: answer.into(),
                            proposal_id: None,
                            undoes_decision_id: None,
                        }),
                        moved,
                    )
                })
                .map_err(answer_refused)
        })?;
        answered_response(CurationApply::NAME, written)
    }

    /// `curation.answers`: the ledger.
    pub(super) fn corrections_answers(
        &self,
        stores: &Stores,
        params: AnswersParams,
    ) -> Result<AnswerList, RpcError> {
        self.library(stores, |library| library.answers(params).map_err(refused))
    }

    /// `curation.answer`: one answer, and what it rested on.
    pub(super) fn corrections_answer(
        &self,
        stores: &Stores,
        params: &AnswerParams,
    ) -> Result<AnswerGot, RpcError> {
        self.library(stores, |library| {
            library.answer(params.decision_id.into()).map_err(refused)
        })
    }

    /// `library.settings`: whether the library may be asked about, and
    /// whether a call said so.
    pub(super) fn library_settings(&self, stores: &Stores) -> Result<LibrarySettings, RpcError> {
        let set = self.library(stores, |library| library.lookups_set().map_err(refused))?;
        Ok(settings(set))
    }

    /// `library.setSettings`: the change and its receipt are kept in the
    /// library together. Turning lookups off signals the lookup before this
    /// returns, and one that is waiting ends as `lookups_off`. A request may
    /// still start if the lookup has already checked for that signal in its
    /// current poll.
    pub(super) fn library_set_settings(
        &self,
        stores: &Stores,
        session: &Session,
        params: &SetLibrarySettingsParams,
    ) -> Result<LibrarySettingsSet, RpcError> {
        let Some(enabled) = params.lookups else {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "name a setting to change: lookups",
            ));
        };
        let key = params.command_id;
        let request = command_write::<LibrarySetSettings>(key, params, session)?;
        let written = self.library(stores, |library| {
            library
                .set_lookups(request, enabled, move |rev| {
                    let set = LibrarySettingsSet {
                        receipt: Receipt::done(key, Some(revision(rev))),
                        settings: settings(Some(enabled)),
                    };
                    serde_json::to_string(&set).unwrap_or_default()
                })
                .map_err(refused)
        })?;
        // The change is committed before the lookup is told of it, so a
        // request whose turn opens in between may still be sent.
        if !enabled && !written.replayed {
            self.lookups_off.send_replace(());
        }
        stored(LibrarySetSettings::NAME, &written.result_json)
    }

    /// `library.editMetadata`: the library's own value for one field, or
    /// its withdrawal, answered once the catalog shows it or the wait ends.
    pub(super) fn library_edit_metadata(
        &self,
        stores: &Stores,
        session: &Session,
        params: &EditMetadataParams,
    ) -> Result<Receipt, RpcError> {
        let (kind, entity) = match params.target {
            MetadataTarget::Artist { artist_id } => (EntityKind::Artist, artist_id.into()),
            MetadataTarget::Recording { recording_id } => {
                (EntityKind::Recording, recording_id.into())
            }
            MetadataTarget::Track { track_id } => (EntityKind::TrackAppearance, track_id.into()),
            MetadataTarget::Release { release_id } => (EntityKind::Release, release_id.into()),
            MetadataTarget::ReleaseGroup { release_group_id } => {
                (EntityKind::ReleaseGroup, release_group_id.into())
            }
        };
        let request = command_write::<LibraryEditMetadata>(params.command_id, params, session)?;
        let field = params.field.as_stored();
        let projected = self.library(stores, |library| {
            match &params.value {
                Some(value) => library.set_metadata_edit(request, kind, entity, field, value),
                None => library
                    .withdraw_metadata_edit(request, kind, entity, field)
                    .and_then(|withdrawn| {
                        withdrawn.ok_or(ritornel_engine::Error::NotFound(
                            "no edit of that field to withdraw",
                        ))
                    }),
            }
            .map_err(refused)
        })?;
        Ok(edit_receipt(params.command_id, &projected))
    }

    pub(super) async fn lookup_library_async<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&ritornel_engine::LibraryStore) -> Result<T, RpcError> + Send + 'static,
    ) -> Result<T, RpcError> {
        let stopping = || RpcError::new(ErrorCode::Unavailable, "the server is stopping");
        if super::lock(&self.sessions).closed {
            return Err(stopping());
        }
        let core = Arc::clone(self);
        Self::blocking_rpc(move || {
            if super::lock(&core.sessions).closed {
                return Err(stopping());
            }
            core.with_stores(|stores| core.library(stores, |library| work(library)))
                .ok_or_else(stopping)?
        })
        .await
    }

    /// `curation.lookup`: asks the catalogue about the discs of one
    /// album, and keeps each reply. One lookup runs at a time, from its
    /// receipt's check to its commit, so the same question is never sent
    /// twice at once. A lookup that is waiting to send a request, or for its
    /// reply, when the library's switch is turned off ends there and keeps
    /// nothing. One that has every reply by then goes on to keep them. The
    /// replies and the receipt are kept in one write: a call sent again with
    /// its key is answered from the receipt and asks nothing.
    ///
    /// Awaits the catalogue natively on the Tokio runtime and offloads SQLite
    /// steps and JSON reply validation to the blocking pool, so a lookup never
    /// occupies a blocking thread while awaiting HTTP or DNS resolution.
    pub(super) async fn corrections_lookup_async(
        self: &Arc<Self>,
        session: &Session,
        params: LookupParams,
    ) -> Result<LookupDone, RpcError> {
        let key = params.command_id;
        let command = Command {
            id: key.into(),
            fingerprint: fingerprint::<CurationLookup>(&params)?,
        };
        let _one_at_a_time = self.lookup.lock().await;
        if let Some(done) = self
            .lookup_library_async(move |library| library.replay(&command).map_err(refused))
            .await?
        {
            return stored(CurationLookup::NAME, &done.result_json);
        }
        if params.release_id.is_none() == params.folder.is_none() {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "name one album: a release or a folder",
            ));
        }
        if self.services.musicbrainz_off {
            return Err(musicbrainz_off());
        }
        let Some(catalogue) = self.services.catalogue.clone() else {
            return Err(RpcError::not_built("MusicBrainz"));
        };
        let off = || {
            RpcError::new(
                ErrorCode::Unavailable,
                "asking MusicBrainz is off for this library: turn it on with library.setSettings",
            )
            .with_reason(ErrorReason::LookupsOff)
        };
        // Watched from before the switch is read, so no change is missed.
        let mut turned_off = self.lookups_off.subscribe();
        if !self
            .lookup_library_async(|library| library.lookups_enabled().map_err(refused))
            .await?
        {
            return Err(off());
        }
        let (album, root, folder) = (
            params.release_id,
            params.root.clone(),
            params.folder.clone(),
        );
        let discs = self
            .lookup_library_async(move |library| {
                library
                    .discs_of(album.map(Into::into), root, folder)
                    .map_err(answer_refused)
            })
            .await?;
        let Some(first) = discs.first() else {
            return Err(RpcError::new(
                ErrorCode::NotFound,
                "that album has no disc layout to ask about",
            )
            .with_reason(ErrorReason::NoDiscs));
        };
        let question = catalogue.disc(first);
        let asked = Asked {
            catalog: catalogue.description().key,
            kind: question.kind,
            includes: question.includes,
        };
        let mut outcomes: Vec<(LookupOutcome, Option<String>)> = Vec::new();
        let mut replies = Vec::new();
        for disc in &discs {
            let disc_check = disc.clone();
            let had = self
                .lookup_library_async(move |library| {
                    library.replied(asked, &disc_check).map_err(refused)
                })
                .await?;
            if had && !params.again {
                outcomes.push((LookupOutcome::Kept, None));
                continue;
            }
            let question = catalogue.disc(disc);
            let asked = tokio::select! {
                // Looked at first, so a turn that opens with the signal already
                // sent is not taken. A signal sent later in the same poll is
                // seen at the next one.
                biased;
                _ = turned_off.changed() => return Err(off()),
                asked = catalogue.ask(&question, Priority::Interactive) => asked,
            };
            let reply = match asked {
                Ok(reply) => {
                    // MusicBrainz replies can be up to 16 MiB of JSON; validate
                    // off async workers so parsing never stalls unrelated tasks.
                    let disc_id = disc.clone();
                    let (valid, reply) = Self::blocking_rpc(move || {
                        let valid = reads_as_disc_reply(&disc_id, reply.status, &reply.body);
                        Ok((valid, reply))
                    })
                    .await?;
                    if valid {
                        Ok(reply)
                    } else {
                        Err(ritornel_source::Error::source(
                            "MusicBrainz's reply could not be read",
                        ))
                    }
                }
                Err(error) => Err(error),
            };
            match reply {
                Ok(reply) => {
                    let outcome = if reply.status == 404 {
                        LookupOutcome::NotFound
                    } else {
                        LookupOutcome::Replied
                    };
                    outcomes.push((outcome, None));
                    replies.push(KeptReply {
                        key: disc.clone(),
                        status: reply.status,
                        body: reply.body,
                    });
                }
                Err(error) => outcomes.push((LookupOutcome::Failed, Some(error.to_string()))),
            }
        }
        let request = WriteRequest {
            method: CurationLookup::NAME,
            command: Some(command),
            client: session.client(),
        };
        let keys = discs.clone();
        let written = self
            .lookup_library_async(move |library| {
                library
                    .keep_replies(request, asked, replies, keys, move |rev, mut albums| {
                        let done = LookupDone {
                            receipt: Receipt::done(key, Some(revision(rev))),
                            discs: discs
                                .into_iter()
                                .zip(outcomes)
                                .map(|(disc_id, (outcome, failure))| DiscLookup {
                                    albums: albums.remove(&disc_id).unwrap_or_default(),
                                    disc_id,
                                    outcome,
                                    failure,
                                })
                                .collect(),
                        };
                        serde_json::to_string(&done).unwrap_or_default()
                    })
                    .map_err(refused)
            })
            .await?;
        stored(CurationLookup::NAME, &written.result_json)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use ritornel_contract::{CommandId, ProposalId};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use ritornel_contract::{CONTRACT_VERSION, ErrorCode, Frame, Request, RequestId};
    #[cfg(feature = "musicbrainz")]
    use ritornel_engine::identification::Policy;
    use ritornel_engine::{OsEntropy, ScanSettings, ServerStore, SystemClock, run_scan};
    use ritornel_source::{BoxFuture, Catalogue, Description, Error, Priority, Question, Reply};
    use serde_json::{Value, json};

    use super::Core;
    #[cfg(feature = "musicbrainz")]
    use crate::config::Flags;
    use crate::data_dir::DataDir;
    use crate::dispatch::{CoreServices, OpenedStores};
    use crate::session::{Session, SessionGrant};
    use crate::testing::{Scratch, SetClock};

    /// The engine's invented disc: three tracks of 75, 120 and 90 sectors.
    pub(crate) const DISC: &str = "YuBQA_w4y7cbiR1haQP4UVic4Ko-";
    pub(crate) const REPLY: &str =
        include_str!("../../../../fixtures/musicbrainz/disc-tin-weather.json");

    /// That reply, its tracks titled as [`write_disc_as`] titles the files.
    #[cfg(feature = "musicbrainz")]
    pub(crate) fn fitting_reply() -> Value {
        let mut reply: Value = serde_json::from_str(REPLY).unwrap();
        for release in reply["releases"].as_array_mut().unwrap() {
            for medium in release["media"].as_array_mut().unwrap() {
                for track in medium["tracks"].as_array_mut().unwrap() {
                    track["title"] = json!("A Song");
                }
            }
        }
        reply
    }

    /// What the catalogues of these tests say they are.
    const RECORDED: Description = Description {
        key: "musicbrainz",
        name: "MusicBrainz",
        pace: std::time::Duration::ZERO,
        concurrency: 1,
        backoff: &[],
    };

    /// A catalogue of recorded replies: what it was asked, and whether it
    /// fails.
    #[derive(Debug, Default)]
    struct Recorded {
        replies: Mutex<HashMap<String, (u16, String)>>,
        asked: Mutex<Vec<String>>,
        failing: Mutex<bool>,
        gate: Mutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                tokio::sync::oneshot::Receiver<()>,
            )>,
        >,
    }

    impl Catalogue for Recorded {
        fn description(&self) -> &'static Description {
            &RECORDED
        }

        fn disc(&self, disc_id: &str) -> Question {
            Question {
                kind: "disc",
                key: disc_id.to_owned(),
                includes: "artist-credits+release-groups+recordings",
            }
        }

        fn ask<'a>(
            &'a self,
            question: &'a Question,
            priority: Priority,
        ) -> BoxFuture<'a, Result<Reply, Error>> {
            // A listener asked for every lookup the server makes.
            assert_eq!(priority, Priority::Interactive);
            let key = question.key.clone();
            Box::pin(async move {
                self.asked.lock().unwrap().push(key.clone());
                let gate = self.gate.lock().unwrap().take();
                if let Some((entered, release)) = gate {
                    entered.send(()).unwrap();
                    tokio::time::timeout(std::time::Duration::from_secs(60), release)
                        .await
                        .expect("catalogue was never released")
                        .expect("catalogue gate dropped");
                }
                if *self.failing.lock().unwrap() {
                    return Err(Error::source("MusicBrainz is busy (503): ask again later"));
                }
                let (status, body) = self
                    .replies
                    .lock()
                    .unwrap()
                    .get(&key)
                    .cloned()
                    .unwrap_or((404, r#"{"error":"Not Found"}"#.to_owned()));
                Ok(Reply { status, body })
            })
        }
    }

    async fn call_async(
        core: &Arc<Core>,
        session: &Arc<Session>,
        method: &str,
        params: Value,
    ) -> Result<Value, (ErrorCode, Value)> {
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
        response.outcome.map_err(|error| {
            (
                error.data.code,
                serde_json::to_value(&error.data.details).unwrap(),
            )
        })
    }

    fn call(
        core: &Core,
        session: &Session,
        method: &str,
        params: Value,
    ) -> Result<Value, (ErrorCode, Value)> {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = core.dispatch(session, request) else {
            panic!("a request gets a response");
        };
        response.outcome.map_err(|error| {
            (
                error.data.code,
                serde_json::to_value(&error.data.details).unwrap(),
            )
        })
    }

    fn key(byte: u8) -> ritornel_contract::Id {
        ritornel_contract::Id::from_bytes([byte; 16])
    }

    /// An AIFF file of CD audio exactly `sectors` long, tagged in an ID3
    /// chunk with its title, artist, album and track.
    pub(crate) fn aiff(sectors: u32, seed: u32, tags: &[(&str, &str)]) -> Vec<u8> {
        let frames = sectors * 588;
        let mut frames_of_tags = Vec::new();
        for (id, text) in tags {
            frames_of_tags.extend_from_slice(id.as_bytes());
            frames_of_tags.extend_from_slice(&(text.len() as u32 + 1).to_be_bytes());
            frames_of_tags.extend_from_slice(&[0, 0, 0]);
            frames_of_tags.extend_from_slice(text.as_bytes());
        }
        let size = frames_of_tags.len() as u32;
        let mut id3 = b"ID3\x03\x00\x00".to_vec();
        id3.extend([21, 14, 7, 0].map(|shift| ((size >> shift) & 0x7f) as u8));
        id3.extend_from_slice(&frames_of_tags);
        if id3.len() % 2 == 1 {
            id3.push(0);
        }
        let mut chunks = b"COMM".to_vec();
        chunks.extend_from_slice(&18u32.to_be_bytes());
        chunks.extend_from_slice(&2u16.to_be_bytes());
        chunks.extend_from_slice(&frames.to_be_bytes());
        chunks.extend_from_slice(&16u16.to_be_bytes());
        chunks.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]);
        chunks.extend_from_slice(b"SSND");
        chunks.extend_from_slice(&(8 + frames * 4).to_be_bytes());
        chunks.extend_from_slice(&[0; 8]);
        for frame in 0..frames {
            let sample = (frame.wrapping_mul(seed.wrapping_mul(2_654_435_761)) >> 16) as u16;
            chunks.extend_from_slice(&sample.to_be_bytes());
            chunks.extend_from_slice(&sample.to_be_bytes());
        }
        chunks.extend_from_slice(b"ID3 ");
        chunks.extend_from_slice(&(id3.len() as u32).to_be_bytes());
        chunks.extend_from_slice(&id3);
        let mut file = b"FORM".to_vec();
        file.extend_from_slice(&(4 + chunks.len() as u32).to_be_bytes());
        file.extend_from_slice(b"AIFF");
        file.extend_from_slice(&chunks);
        file
    }

    /// Writes the invented disc, tagged, and its log, into a folder.
    fn write_disc(folder: &std::path::Path) {
        write_disc_as(folder, "Tin Weather");
    }

    /// The same, tagged as this album.
    pub(crate) fn write_disc_as(folder: &std::path::Path, album: &str) {
        std::fs::create_dir_all(folder).unwrap();
        let mut log =
            String::from("Exact Audio Copy\n Track | Start | Length | Start sector | End sector\n");
        for (n, (start, length)) in [(0u32, 75u32), (75, 120), (195, 90)]
            .into_iter()
            .enumerate()
        {
            let number = (n + 1).to_string();
            let tags = [
                ("TIT2", "A Song"),
                ("TPE1", "Moss Arcade"),
                ("TALB", album),
                ("TRCK", number.as_str()),
            ];
            std::fs::write(
                folder.join(format!("{number:0>2} Track.aiff")),
                aiff(length, n as u32 + 1, &tags),
            )
            .unwrap();
            log.push_str(&format!(
                "  {number} | 0:00.00 | 0:01.00 | {start} | {}\n",
                start + length - 1
            ));
        }
        std::fs::write(folder.join("Tin Weather.log"), log).unwrap();
    }

    /// A hub with a library of one folder: the invented disc and its log,
    /// scanned. The catalogue is recorded, so nothing is sent anywhere.
    fn hub(catalogue: Option<Arc<Recorded>>) -> (Arc<Core>, Scratch, Arc<Session>) {
        hub_with_clock(
            catalogue.map(|catalogue| catalogue as Arc<dyn Catalogue>),
            Arc::new(SystemClock),
        )
    }

    fn hub_with_clock(
        catalogue: Option<Arc<dyn Catalogue>>,
        clock: Arc<dyn ritornel_engine::Clock>,
    ) -> (Arc<Core>, Scratch, Arc<Session>) {
        let scratch = Scratch::new();
        write_disc(&scratch.path().join("music/Moss Arcade/Tin Weather"));
        scanned(scratch, catalogue, clock)
    }

    /// The MusicBrainz that a server asks whose `config.toml` names `url`.
    #[cfg(feature = "musicbrainz")]
    fn musicbrainz(url: &str) -> Option<Arc<dyn Catalogue>> {
        let file = format!("[musicbrainz]\nurl = \"{url}\"\npace_ms = 0\n");
        let scratch = Scratch::new();
        std::fs::write(scratch.path().join("config.toml"), file).unwrap();
        let env = crate::testing::env(&[]);
        let settings = crate::config::load(scratch.path(), &Flags::default(), &env).unwrap();
        let policy = Arc::new(Policy::shipped().unwrap());
        super::catalogue(&settings.musicbrainz, policy).map(|(catalogue, _)| catalogue)
    }

    /// A hub whose library is the folder `music` in `scratch`, scanned.
    pub(crate) fn scanned(
        scratch: Scratch,
        catalogue: Option<Arc<dyn Catalogue>>,
        clock: Arc<dyn ritornel_engine::Clock>,
    ) -> (Arc<Core>, Scratch, Arc<Session>) {
        let services = CoreServices {
            catalogue,
            ..Default::default()
        };
        scanned_with(scratch, services, clock)
    }

    /// The same, with these services.
    pub(crate) fn scanned_with(
        scratch: Scratch,
        services: CoreServices,
        clock: Arc<dyn ritornel_engine::Clock>,
    ) -> (Arc<Core>, Scratch, Arc<Session>) {
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store = ServerStore::open_in_memory(clock.clone(), Arc::new(OsEntropy)).unwrap();
        let (identity, issued) = store.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
        let core = Core::new(
            OpenedStores::new(store, None),
            &identity,
            &dir,
            verifier,
            clock,
            Arc::new(OsEntropy),
            services,
        )
        .unwrap();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let hello = json!({
            "name": "test",
            "kind": "cli",
            "version": "1",
            "contractVersion": CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        });
        call(&core, &session, "server.hello", hello).unwrap();
        call(
            &core,
            &session,
            "library.create",
            json!({ "commandId": CommandId::from(key(0xc0)) }),
        )
        .unwrap();
        let added = call(
            &core,
            &session,
            "sources.add",
            json!({ "commandId": CommandId::from(key(0xc1)), "name": "music",
                    "path": scratch.path().join("music").to_str().unwrap() }),
        )
        .unwrap();
        call(
            &core,
            &session,
            "library.scan",
            json!({
                "commandId": CommandId::from(key(0xc2)),
                "sourceId": added["source"]["sourceId"],
            }),
        )
        .unwrap();
        core.with_library(|server, library| {
            let job = server
                .claim_job(ritornel_contract::Id::from_bytes([0xb0; 16]))
                .unwrap()
                .unwrap();
            let row = job.id;
            run_scan(job, server, library, ScanSettings::default()).unwrap();
            server
                .finish_job(row, ritornel_engine::JobState::Succeeded, None)
                .unwrap();
        })
        .unwrap();
        (core, scratch, session)
    }

    async fn lookup(
        core: &Arc<Core>,
        session: &Arc<Session>,
        byte: u8,
        again: bool,
    ) -> Result<Value, (ErrorCode, Value)> {
        call_async(
            core,
            session,
            "curation.lookup",
            json!({
                "commandId": CommandId::from(key(byte)),
                "folder": "Moss Arcade/Tin Weather",
                "again": again,
            }),
        )
        .await
    }

    fn switch(core: &Core, session: &Session, byte: u8, enabled: bool) {
        let set = call(
            core,
            session,
            "library.setSettings",
            json!({ "commandId": CommandId::from(key(byte)), "lookups": enabled }),
        )
        .unwrap();
        assert_eq!(
            set["settings"]["lookups"],
            json!({ "value": enabled, "setBy": "call" })
        );
    }

    #[tokio::test]
    async fn shutdown_can_close_the_stores_while_a_lookup_waits_for_the_catalogue() {
        let catalogue = Arc::new(Recorded::default());
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        *catalogue.gate.lock().unwrap() = Some((entered, gate));
        let (core, _scratch, session) = hub(Some(catalogue));
        switch(&core, &session, 1, true);
        let request = tokio::spawn({
            let (core, session) = (Arc::clone(&core), Arc::clone(&session));
            async move { lookup(&core, &session, 2, false).await }
        });
        waiting.await.expect("lookup never reached the catalogue");
        core.close_sessions();
        core.close_store().unwrap();
        release.send(()).unwrap();
        assert_eq!(
            request.await.unwrap().unwrap_err().0,
            ErrorCode::Unavailable
        );
    }

    #[tokio::test]
    async fn nothing_is_asked_until_the_library_says_it_may_be() {
        let catalogue = Arc::new(Recorded::default());
        let (core, _scratch, session) = hub(Some(catalogue.clone()));
        assert_eq!(
            call(&core, &session, "library.settings", json!({})).unwrap(),
            json!({ "lookups": { "value": false, "setBy": "default" } })
        );
        let refused = lookup(&core, &session, 1, false).await.unwrap_err();
        assert_eq!(refused.0, ErrorCode::Unavailable);
        assert_eq!(refused.1["reason"], "lookups_off");
        // A change that names no setting is refused.
        assert_eq!(
            call(
                &core,
                &session,
                "library.setSettings",
                json!({ "commandId": CommandId::from(key(9)) })
            )
            .unwrap_err()
            .0,
            ErrorCode::Invalid
        );
        switch(&core, &session, 2, true);
        switch(&core, &session, 3, false);
        // Kept under the namespace of the calls that read it.
        let kept = call(
            &core,
            &session,
            "ops.table",
            json!({ "db": "library", "table": "library_setting",
                    "column": "key", "equals": "curation.lookups" }),
        )
        .unwrap();
        assert_eq!(kept["total"], 1, "{kept}");
        assert_eq!(
            lookup(&core, &session, 4, false).await.unwrap_err().1["reason"],
            "lookups_off"
        );
        assert!(catalogue.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_server_built_without_musicbrainz_says_so() {
        let (core, _scratch, session) = hub(None);
        switch(&core, &session, 2, true);
        let refused = lookup(&core, &session, 1, false).await.unwrap_err();
        assert_eq!(
            (refused.0, refused.1["reason"].clone()),
            (ErrorCode::Unsupported, json!("not_built"))
        );
    }

    /// Whatever the library's own switch says: the settings go before it.
    #[tokio::test]
    async fn a_server_whose_settings_turn_musicbrainz_off_says_so() {
        let scratch = Scratch::new();
        write_disc(&scratch.path().join("music/Moss Arcade/Tin Weather"));
        let services = CoreServices {
            musicbrainz_off: true,
            ..Default::default()
        };
        let (core, _scratch, session) = scanned_with(scratch, services, Arc::new(SystemClock));
        switch(&core, &session, 2, true);
        let refused = lookup(&core, &session, 1, false).await.unwrap_err();
        assert_eq!(
            (refused.0, refused.1["reason"].clone()),
            (ErrorCode::Unavailable, json!("lookups_off"))
        );
    }

    #[tokio::test]
    async fn a_disc_is_asked_about_once_and_its_reply_names_the_album() {
        let catalogue = Arc::new(Recorded::default());
        catalogue
            .replies
            .lock()
            .unwrap()
            .insert(DISC.to_owned(), (200, REPLY.to_owned()));
        let (core, _scratch, session) = hub(Some(catalogue.clone()));
        switch(&core, &session, 2, true);

        let done = lookup(&core, &session, 3, false).await.unwrap();
        assert_eq!(done["status"], "done");
        let disc = &done["discs"][0];
        assert_eq!(
            (disc["discId"].as_str(), disc["outcome"].as_str()),
            (Some(DISC), Some("replied"))
        );
        assert_eq!(
            disc["albums"],
            json!([{ "mbReleaseGroupId": "00000000-0000-4000-8000-0000000000b1",
                     "title": "Tin Weather", "artist": "Moss Arcade", "firstYear": 2004,
                     "releases": 2 }])
        );
        // Sent again with its key: the same answer, and nothing asked.
        assert_eq!(lookup(&core, &session, 3, false).await.unwrap(), done);
        // Asked again with a new key: the reply is kept, so it is not sent.
        let kept = lookup(&core, &session, 4, false).await.unwrap();
        assert_eq!(kept["discs"][0]["outcome"], "kept");
        assert_eq!(kept["discs"][0]["albums"], disc["albums"]);
        assert_eq!(*catalogue.asked.lock().unwrap(), [DISC]);
        // Unless asked to.
        lookup(&core, &session, 5, true).await.unwrap();
        assert_eq!(catalogue.asked.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn reply_names_albums_only_by_lower_case_musicbrainz_ids() {
        let group = "00000000-0000-4000-8000-0000000000b1";
        for (id, albums) in [
            ("not-a-uuid", json!([])),
            (&group.to_ascii_uppercase()[..], json!([group])),
        ] {
            let catalogue = Arc::new(Recorded::default());
            let reply = REPLY.replace(group, id);
            catalogue
                .replies
                .lock()
                .unwrap()
                .insert(DISC.to_owned(), (200, reply));
            let (core, _scratch, session) = hub(Some(catalogue));
            switch(&core, &session, 2, true);
            let done = lookup(&core, &session, 3, false).await.unwrap();
            let disc = &done["discs"][0];
            assert_eq!(disc["outcome"], "replied", "{id}");
            let found: Vec<_> = disc["albums"]
                .as_array()
                .unwrap()
                .iter()
                .map(|album| album["mbReleaseGroupId"].clone())
                .collect();
            assert_eq!(json!(found), albums, "{id}");
        }
    }

    #[tokio::test]
    async fn no_such_disc_is_kept_as_a_reply_and_a_failure_is_not() {
        let catalogue = Arc::new(Recorded::default());
        let (core, _scratch, session) = hub(Some(catalogue.clone()));
        switch(&core, &session, 2, true);

        *catalogue.failing.lock().unwrap() = true;
        let failed = lookup(&core, &session, 3, false).await.unwrap();
        assert_eq!(failed["discs"][0]["outcome"], "failed");
        assert_eq!(
            failed["discs"][0]["failure"],
            "MusicBrainz is busy (503): ask again later"
        );

        *catalogue.failing.lock().unwrap() = false;
        let unknown = lookup(&core, &session, 4, false).await.unwrap();
        assert_eq!(unknown["discs"][0]["outcome"], "not_found");
        assert_eq!(unknown["discs"][0]["albums"], json!([]));
        // "Not found" is an answer: it is not asked again.
        assert_eq!(
            lookup(&core, &session, 5, false).await.unwrap()["discs"][0]["outcome"],
            "kept"
        );
        assert_eq!(catalogue.asked.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_album_names_one_folder_or_one_release_and_must_have_a_disc() {
        let catalogue = Arc::new(Recorded::default());
        let (core, _scratch, session) = hub(Some(catalogue));
        switch(&core, &session, 2, true);
        let neither = call_async(
            &core,
            &session,
            "curation.lookup",
            json!({ "commandId": CommandId::from(key(3)) }),
        )
        .await;
        assert_eq!(neither.unwrap_err().0, ErrorCode::Invalid);
        let nowhere = call_async(
            &core,
            &session,
            "curation.lookup",
            json!({ "commandId": CommandId::from(key(4)), "folder": "Elsewhere" }),
        )
        .await;
        assert_eq!(nowhere.unwrap_err().1["reason"], "no_discs");
    }

    #[tokio::test]
    async fn a_release_names_the_discs_of_the_folders_its_files_are_in() {
        let catalogue = Arc::new(Recorded::default());
        let (core, _scratch, session) = hub(Some(catalogue.clone()));
        switch(&core, &session, 2, true);
        let found = call(
            &core,
            &session,
            "library.search",
            json!({ "text": "A Song" }),
        )
        .unwrap();
        let release = found["tracks"][0]["releaseId"].clone();
        assert!(release.is_string(), "{found}");
        let done = call_async(
            &core,
            &session,
            "curation.lookup",
            json!({ "commandId": CommandId::from(key(3)), "releaseId": release }),
        )
        .await
        .unwrap();
        assert_eq!(done["discs"][0]["discId"], DISC);
        assert_eq!(*catalogue.asked.lock().unwrap(), [DISC]);
        let unknown = call_async(
            &core,
            &session,
            "curation.lookup",
            json!({
                "commandId": CommandId::from(key(4)),
                "releaseId": ritornel_contract::ReleaseId::from(key(0x77)),
            }),
        )
        .await;
        assert_eq!(unknown.unwrap_err().0, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn a_folder_two_roots_have_is_asked_about_only_in_the_root_named() {
        let catalogue = Arc::new(Recorded::default());
        let (core, scratch, session) = hub(Some(catalogue.clone()));
        switch(&core, &session, 2, true);
        // A second root with a folder of the same path and the same disc.
        write_disc(&scratch.path().join("other/Moss Arcade/Tin Weather"));
        let added = call(
            &core,
            &session,
            "sources.add",
            json!({ "commandId": CommandId::from(key(0xd1)), "name": "other",
                    "path": scratch.path().join("other").to_str().unwrap() }),
        )
        .unwrap();
        call(
            &core,
            &session,
            "library.scan",
            json!({
                "commandId": CommandId::from(key(0xd2)),
                "sourceId": added["source"]["sourceId"],
            }),
        )
        .unwrap();
        core.with_library(|server, library| {
            let job = server
                .claim_job(ritornel_contract::Id::from_bytes([0xb1; 16]))
                .unwrap()
                .unwrap();
            run_scan(job, server, library, ScanSettings::default()).unwrap();
        })
        .unwrap();
        let either = lookup(&core, &session, 3, false).await.unwrap_err();
        assert_eq!(either.0, ErrorCode::Invalid);
        assert!(catalogue.asked.lock().unwrap().is_empty());
        let named = call_async(
            &core,
            &session,
            "curation.lookup",
            json!({
                "commandId": CommandId::from(key(4)),
                "folder": "Moss Arcade/Tin Weather",
                "root": "other",
            }),
        )
        .await;
        assert_eq!(named.unwrap()["discs"][0]["outcome"], "not_found");
    }

    #[tokio::test]
    async fn a_reply_that_does_not_read_as_one_about_the_disc_is_a_failure_and_is_not_kept() {
        let catalogue = Arc::new(Recorded::default());
        catalogue.replies.lock().unwrap().insert(
            DISC.to_owned(),
            (200, r#"{"id":"another","releases":[]}"#.to_owned()),
        );
        let (core, _scratch, session) = hub(Some(catalogue.clone()));
        switch(&core, &session, 2, true);
        let failed = lookup(&core, &session, 3, false).await.unwrap();
        assert_eq!(failed["discs"][0]["outcome"], "failed");
        assert_eq!(
            failed["discs"][0]["failure"],
            "MusicBrainz's reply could not be read"
        );
        // Nothing was kept, so it is asked again.
        lookup(&core, &session, 4, false).await.unwrap();
        assert_eq!(catalogue.asked.lock().unwrap().len(), 2);
    }

    /// The real client against a fake MusicBrainz on loopback.
    #[cfg(feature = "musicbrainz")]
    #[tokio::test]
    async fn the_server_asks_musicbrainz_through_its_client() {
        use ritornel_musicbrainz::USER_AGENT;
        use ritornel_musicbrainz::fake::FakeMusicBrainz;

        let fake = FakeMusicBrainz::start();
        fake.reply(DISC, 200, REPLY);
        let (core, _scratch, session) =
            hub_with_clock(musicbrainz(&fake.base_url()), Arc::new(SystemClock));
        switch(&core, &session, 2, true);
        let done = lookup(&core, &session, 3, false).await.unwrap();
        assert_eq!(done["discs"][0]["albums"][0]["title"], "Tin Weather");
        let seen = fake.seen();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].path.starts_with(&format!("/ws/2/discid/{DISC}?")));
        assert_eq!(seen[0].user_agent, USER_AGENT);
    }

    #[cfg(feature = "musicbrainz")]
    #[tokio::test]
    async fn busy_reply_leaves_the_kept_reply_current() {
        use ritornel_musicbrainz::fake::FakeMusicBrainz;

        let fake = FakeMusicBrainz::start();
        fake.reply(DISC, 200, REPLY);
        let (core, _scratch, session) =
            hub_with_clock(musicbrainz(&fake.base_url()), Arc::new(SystemClock));
        switch(&core, &session, 2, true);
        let kept = lookup(&core, &session, 3, false).await.unwrap();
        assert_eq!(kept["discs"][0]["outcome"], "replied");

        fake.reply_page_with(DISC, 0, 503, &[("Retry-After", "30")], "slow down");
        let busy = lookup(&core, &session, 4, true).await.unwrap();
        assert_eq!(busy["discs"][0]["outcome"], "failed");
        assert_eq!(
            busy["discs"][0]["failure"],
            "MusicBrainz is busy (503): ask again later"
        );
        assert_eq!(busy["discs"][0]["albums"], kept["discs"][0]["albums"]);
        // The first reply is still the current one, so nothing is asked.
        let after = lookup(&core, &session, 5, false).await.unwrap();
        assert_eq!(after["discs"][0]["outcome"], "kept");
        assert_eq!(after["discs"][0]["albums"], kept["discs"][0]["albums"]);
        assert_eq!(fake.seen().len(), 2);
    }

    #[tokio::test]
    async fn turning_lookups_off_goes_before_a_turn_that_opens_with_it() {
        let catalogue = Arc::new(Recorded::default());
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (open, gate) = tokio::sync::oneshot::channel();
        *catalogue.gate.lock().unwrap() = Some((entered, gate));
        let (core, _scratch, session) = hub(Some(catalogue));
        switch(&core, &session, 2, true);
        let looking = tokio::spawn({
            let (core, session) = (Arc::clone(&core), Arc::clone(&session));
            async move { lookup(&core, &session, 3, false).await }
        });
        waiting.await.expect("lookup never reached the catalogue");
        // Nothing else runs between the two on this one thread, so the
        // lookup finds both when it is next polled.
        open.send(()).unwrap();
        switch(&core, &session, 4, false);
        let (_, details) = looking.await.unwrap().unwrap_err();
        assert_eq!(details["reason"], "lookups_off");
    }

    #[tokio::test]
    async fn replayed_switch_off_leaves_a_waiting_lookup() {
        let catalogue = Arc::new(Recorded::default());
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (open, gate) = tokio::sync::oneshot::channel();
        *catalogue.gate.lock().unwrap() = Some((entered, gate));
        let (core, _scratch, session) = hub(Some(catalogue));
        switch(&core, &session, 2, false);
        switch(&core, &session, 3, true);
        let looking = tokio::spawn({
            let (core, session) = (Arc::clone(&core), Arc::clone(&session));
            async move { lookup(&core, &session, 4, false).await }
        });
        waiting.await.expect("lookup never reached the catalogue");
        // The first command again: it changes nothing, and lookups stay on.
        switch(&core, &session, 2, false);
        open.send(()).unwrap();
        let done = looking.await.unwrap().unwrap();
        assert_eq!(done["discs"][0]["outcome"], "not_found");
    }

    /// The client, a fake for it to ask and a hub, for tests that pause
    /// the clock. Lookups are on.
    #[cfg(feature = "musicbrainz")]
    struct PausedHub {
        fake: ritornel_musicbrainz::fake::FakeMusicBrainz,
        catalogue: Arc<dyn Catalogue>,
        core: Arc<Core>,
        session: Arc<Session>,
        _scratch: Scratch,
    }

    #[cfg(feature = "musicbrainz")]
    impl PausedHub {
        fn start() -> Self {
            let fake = ritornel_musicbrainz::fake::FakeMusicBrainz::start();
            let catalogue = musicbrainz(&fake.base_url()).unwrap();
            let (core, scratch, session) =
                hub_with_clock(Some(Arc::clone(&catalogue)), Arc::new(SystemClock));
            switch(&core, &session, 2, true);
            Self {
                fake,
                catalogue,
                core,
                session,
                _scratch: scratch,
            }
        }

        fn lookup(&self, byte: u8, again: bool) -> Looking {
            let (core, session) = (Arc::clone(&self.core), Arc::clone(&self.session));
            tokio::spawn(async move { lookup(&core, &session, byte, again).await })
        }

        /// Asks about another disc, for a listener, and has the reply hold
        /// every request back for 18 seconds. Released after 5, that is too
        /// long for this one, which gives up at once, and not for one that is
        /// asked by then.
        fn ask_and_be_refused(&self) -> tokio::task::JoinHandle<Result<Reply, Error>> {
            self.fake
                .refuse_once(OTHER, 0, 503, &[("Retry-After", "18")]);
            let catalogue = Arc::clone(&self.catalogue);
            tokio::spawn(async move {
                let question = catalogue.disc(OTHER);
                catalogue.ask(&question, Priority::Interactive).await
            })
        }

        /// Turns lookups off while `looking` waits for its turn, and checks
        /// that it ends as refused, with the clock standing still.
        async fn turn_off(&self, looking: Looking) {
            // Nothing is under way: the service is left alone.
            pass(5).await;
            assert!(!looking.is_finished());
            switch(&self.core, &self.session, 0x0f, false);
            let (code, details) = ended(looking).await.unwrap_err();
            assert_eq!(code, ErrorCode::Unavailable);
            assert_eq!(details["reason"], "lookups_off");
        }
    }

    /// A disc that nothing in the library has.
    #[cfg(feature = "musicbrainz")]
    const OTHER: &str = "FernDepot.PaperTides.Disc01-";

    #[cfg(feature = "musicbrainz")]
    type Looking = tokio::task::JoinHandle<Result<Value, (ErrorCode, Value)>>;

    /// Moves the paused clock, once every task waits for time to pass. No
    /// request may be under way but one the fake holds.
    #[cfg(feature = "musicbrainz")]
    async fn pass(seconds: u64) {
        // sleep: a paused clock moves only once every other task waits and no
        // blocking one runs, so a lookup has reached its wait by then.
        tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
    }

    /// Runs the other tasks until `done` with a paused clock standing
    /// still, which would run a request's timeout out if this waited.
    #[cfg(feature = "musicbrainz")]
    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "never {what}");
            tokio::task::yield_now().await;
        }
    }

    #[cfg(feature = "musicbrainz")]
    async fn ended<T>(asking: tokio::task::JoinHandle<T>) -> T {
        until("ended", || asking.is_finished()).await;
        asking.await.unwrap()
    }

    #[cfg(feature = "musicbrainz")]
    #[tokio::test(start_paused = true)]
    async fn turning_lookups_off_ends_one_that_waits_out_a_cooldown() {
        let hub = PausedHub::start();
        hub.fake.reply_page(DISC, 0, 200, REPLY);
        let kept = ended(hub.lookup(3, false)).await.unwrap();
        assert_eq!(kept["discs"][0]["outcome"], "replied");
        hub.fake
            .reply_page(DISC, 0, 404, r#"{"error":"Not Found"}"#);

        let held = hub.fake.hold(OTHER);
        let other = hub.ask_and_be_refused();
        pass(5).await;
        drop(held);
        ended(other).await.unwrap_err();
        hub.turn_off(hub.lookup(5, true)).await;
        assert_eq!(hub.fake.seen().len(), 2);
        // The first reply is still the current one.
        switch(&hub.core, &hub.session, 6, true);
        let after = ended(hub.lookup(7, false)).await.unwrap();
        assert_eq!(after["discs"][0]["outcome"], "kept");
        assert_eq!(after["discs"][0]["albums"], kept["discs"][0]["albums"]);
    }

    #[cfg(feature = "musicbrainz")]
    #[tokio::test(start_paused = true)]
    async fn turning_lookups_off_ends_one_that_waits_for_a_later_page() {
        let hub = PausedHub::start();
        let releases: Vec<Value> = (0..25).map(|n| json!({ "id": n.to_string() })).collect();
        let page = json!({ "id": DISC, "releases": releases }).to_string();
        hub.fake.reply_page(DISC, 0, 200, &page);

        // Another lookup, queued during the first page, is refused before the
        // second page has its turn.
        let held = hub.fake.hold(DISC);
        let looking = hub.lookup(3, false);
        until("asked for the first page", || hub.fake.seen().len() == 1).await;
        let other = hub.ask_and_be_refused();
        pass(5).await;
        drop(held);
        ended(other).await.unwrap_err();

        hub.turn_off(looking).await;
        // The first page and the other, and no second page.
        assert_eq!(hub.fake.seen().len(), 2);
        // Nothing was kept of the first page, so the disc is asked again, once
        // the service was left alone for as long as it said.
        pass(18).await;
        switch(&hub.core, &hub.session, 6, true);
        hub.fake
            .reply_page(DISC, 0, 404, r#"{"error":"Not Found"}"#);
        let after = ended(hub.lookup(7, false)).await.unwrap();
        assert_eq!(after["discs"][0]["outcome"], "not_found");
    }

    #[test]
    fn lookup_does_not_starve_blocking_pool_work_on_single_blocking_thread() {
        /// Catalogue that spawns a blocking task (as reqwest's DNS resolver
        /// does) while answering `ask`.
        #[derive(Debug)]
        struct DnsLikeCatalogue;

        impl Catalogue for DnsLikeCatalogue {
            fn description(&self) -> &'static Description {
                &RECORDED
            }

            fn disc(&self, disc_id: &str) -> Question {
                Question {
                    kind: "disc",
                    key: disc_id.to_owned(),
                    includes: "artist-credits+release-groups+recordings",
                }
            }

            fn ask<'a>(
                &'a self,
                _: &'a Question,
                _: Priority,
            ) -> BoxFuture<'a, Result<Reply, Error>> {
                Box::pin(async move {
                    let body = tokio::task::spawn_blocking(|| REPLY.to_owned())
                        .await
                        .unwrap();
                    Ok(Reply { status: 200, body })
                })
            }
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (core, _scratch, session) =
                hub_with_clock(Some(Arc::new(DnsLikeCatalogue)), Arc::new(SystemClock));
            switch(&core, &session, 2, true);
            let done = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                lookup(&core, &session, 3, false),
            )
            .await
            .expect("lookup starved the single blocking thread needed for DNS")
            .unwrap();
            assert_eq!(done["discs"][0]["outcome"], "replied");
        });
    }

    #[tokio::test]
    async fn linked_lookup_records_peer_activity_and_keeps_hub_awake() {
        let catalogue = Arc::new(Recorded::default());
        catalogue
            .replies
            .lock()
            .unwrap()
            .insert(DISC.to_owned(), (200, REPLY.to_owned()));
        let t0 = 1_700_000_000_000;
        let t1 = t0 + 10_000;
        let clock = Arc::new(SetClock::at(t0));
        let (core, _scratch, owner) = hub_with_clock(Some(catalogue), clock.clone());
        switch(&core, &owner, 2, true);

        let peer = ritornel_contract::Id::from_bytes([0x6a; 16]);
        let link = core.open_link(peer, SessionGrant::OWNER).unwrap();
        let hello = json!({
            "name": "satellite",
            "kind": "server",
            "version": "1",
            "contractVersion": CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        });
        call(&core, &link, "server.hello", hello).unwrap();

        clock.set(t1);
        assert_eq!(core.peer_health(peer).last_seen_at_ms, Some(t0));
        let awake_before = {
            let awake = super::super::lock(&core.awake);
            crate::awake::keeps_awake(awake.setting, &awake.activity, core.now_ms())
        };
        assert!(!awake_before);

        let done = lookup(&core, &link, 3, false).await.unwrap();
        assert_eq!(done["discs"][0]["outcome"], "replied");
        assert_eq!(core.peer_health(peer).last_seen_at_ms, Some(t1));
        let awake_after = {
            let awake = super::super::lock(&core.awake);
            crate::awake::keeps_awake(awake.setting, &awake.activity, core.now_ms())
        };
        assert!(awake_after);
    }

    #[test]
    fn revoking_a_linked_session_while_lookup_is_queued_refuses_without_activity_or_catalogue_call()
    {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let catalogue = Arc::new(Recorded::default());
            catalogue
                .replies
                .lock()
                .unwrap()
                .insert(DISC.to_owned(), (200, REPLY.to_owned()));
            let t0 = 1_700_000_000_000;
            let t1 = t0 + 10_000;
            let clock = Arc::new(SetClock::at(t0));
            let (core, _scratch, owner) = hub_with_clock(
                Some(Arc::clone(&catalogue) as Arc<dyn Catalogue>),
                clock.clone(),
            );
            switch(&core, &owner, 2, true);

            let peer = ritornel_contract::Id::from_bytes([0x6b; 16]);
            let link = core.open_link(peer, SessionGrant::OWNER).unwrap();
            let hello = json!({
                "name": "satellite",
                "kind": "server",
                "version": "1",
                "contractVersion": CONTRACT_VERSION,
                "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
            });
            call(&core, &link, "server.hello", hello).unwrap();

            clock.set(t1);
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            });
            started_rx.await.unwrap();

            let fut = lookup(&core, &link, 3, false);
            tokio::pin!(fut);
            tokio::select! {
                biased;
                _ = &mut fut => panic!("lookup should wait behind the occupied blocking pool"),
                _ = tokio::task::yield_now() => {}
            }

            link.close();
            release_tx.send(()).unwrap();
            blocker.await.unwrap();

            let err = tokio::time::timeout(std::time::Duration::from_secs(5), fut)
                .await
                .expect("lookup should finish once blocking thread is released")
                .unwrap_err();
            assert_eq!(err.0, ErrorCode::Unavailable);
            assert!(catalogue.asked.lock().unwrap().is_empty());
            assert_eq!(core.peer_health(peer).last_seen_at_ms, Some(t0));
            let awake_after = {
                let awake = super::super::lock(&core.awake);
                crate::awake::keeps_awake(awake.setting, &awake.activity, core.now_ms())
            };
            assert!(!awake_after);
            let summary = call(&core, &owner, "curation.list", json!({})).unwrap();
            assert_eq!(summary["open"].as_u64(), Some(0));
        });
    }

    #[tokio::test]
    async fn a_disc_asked_about_is_proposed_and_previewed_and_the_preview_writes_nothing() {
        let catalogue = Arc::new(Recorded::default());
        catalogue
            .replies
            .lock()
            .unwrap()
            .insert(DISC.to_owned(), (200, REPLY.to_owned()));
        let (core, _scratch, session) = hub(Some(catalogue));
        let summary = call(&core, &session, "curation.list", json!({})).unwrap();
        assert_eq!(
            (summary["open"].as_u64(), summary["lookups"].as_bool()),
            (Some(0), Some(false))
        );
        switch(&core, &session, 2, true);
        lookup(&core, &session, 3, false).await.unwrap();
        let summary = call(&core, &session, "curation.list", json!({})).unwrap();
        assert_eq!(
            (summary["open"].as_u64(), summary["lookups"].as_bool()),
            (Some(1), Some(true))
        );
        let list = call(&core, &session, "curation.list", json!({})).unwrap();
        let proposal = &list["proposals"][0];
        assert_eq!(proposal["folder"], "Moss Arcade/Tin Weather");
        assert_eq!(proposal["candidates"][0]["title"], "Tin Weather");
        let id = proposal["proposalId"].clone();
        let got = call(&core, &session, "curation.get", json!({ "proposalId": id })).unwrap();
        assert_eq!(got["proposal"]["restsOn"][0]["discId"], DISC);
        assert_eq!(got["proposal"]["files"].as_array().unwrap().len(), 3);
        let revision = got["libraryRevision"].clone();
        let shown = call(
            &core,
            &session,
            "curation.preview",
            json!({ "choices": [{ "proposalId": id }] }),
        )
        .unwrap();
        assert_eq!(shown["after"][0]["primaryType"], "album");
        assert_eq!(shown["after"][0]["firstYear"], 2004);
        assert_eq!(shown["libraryRevision"], revision);
        let none = call(
            &core,
            &session,
            "curation.preview",
            json!({ "choices": [] }),
        );
        assert_eq!(none.unwrap_err().0, ErrorCode::Invalid);
        let unknown = call(
            &core,
            &session,
            "curation.get",
            json!({ "proposalId": ProposalId::from(key(0x55)) }),
        );
        assert_eq!(unknown.unwrap_err().0, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn a_yes_is_kept_refused_when_stale_listed_and_undone() {
        let catalogue = Arc::new(Recorded::default());
        catalogue
            .replies
            .lock()
            .unwrap()
            .insert(DISC.to_owned(), (200, REPLY.to_owned()));
        let (core, _scratch, session) = hub(Some(catalogue));
        switch(&core, &session, 2, true);
        lookup(&core, &session, 3, false).await.unwrap();
        let list = call(&core, &session, "curation.list", json!({})).unwrap();
        let proposal = list["proposals"][0].clone();
        let answer = |fingerprint: &serde_json::Value, byte: u8| {
            call(
                &core,
                &session,
                "curation.apply",
                json!({ "type": "confirm", "commandId": CommandId::from(key(byte)), "answers": [{
                    "proposalId": proposal["proposalId"],
                    "mbReleaseGroupId": proposal["candidates"][0]["mbReleaseGroupId"],
                    "fingerprint": fingerprint,
                }] }),
            )
        };
        let stale = answer(&json!("an older one"), 4).unwrap_err();
        assert_eq!(stale.0, ErrorCode::PlanStale);
        let done = answer(&proposal["fingerprint"], 5).unwrap();
        assert_eq!(done["status"], "done");
        assert_eq!(done["moved"], true);
        let id = done["answers"][0]["decisionId"].clone();
        let ledger = call(&core, &session, "curation.answers", json!({})).unwrap();
        assert_eq!(ledger["answers"][0]["decisionId"], id);
        assert_eq!(ledger["answers"][0]["title"], "Tin Weather");
        assert_eq!(ledger["answers"][0]["proposalId"], proposal["proposalId"]);
        let got = call(
            &core,
            &session,
            "curation.answer",
            json!({ "decisionId": id }),
        )
        .unwrap();
        assert_eq!(got["answer"]["proposalId"], proposal["proposalId"]);
        let undone = call(
            &core,
            &session,
            "curation.apply",
            json!({ "type": "undo", "commandId": CommandId::from(key(6)), "decisionIds": [id] }),
        )
        .unwrap();
        assert_eq!(undone["answers"][0]["undoesDecisionId"], id);
        let list = call(&core, &session, "curation.list", json!({})).unwrap();
        assert_eq!(list["proposals"][0]["proposalId"], proposal["proposalId"]);
        let declined = call(
            &core,
            &session,
            "curation.apply",
            json!({ "type": "decline", "commandId": CommandId::from(key(7)),
                "proposalId": proposal["proposalId"], "fingerprint": proposal["fingerprint"],
                "mbReleaseGroupId": proposal["candidates"][0]["mbReleaseGroupId"] }),
        )
        .unwrap();
        let no = declined["answers"][0]["decisionId"].clone();
        let got = call(
            &core,
            &session,
            "curation.answer",
            json!({ "decisionId": no }),
        )
        .unwrap();
        assert_eq!(got["answer"]["proposalId"], proposal["proposalId"]);
    }

    #[tokio::test]
    async fn a_yes_waits_for_a_scan_that_is_running() {
        let catalogue = Arc::new(Recorded::default());
        catalogue
            .replies
            .lock()
            .unwrap()
            .insert(DISC.to_owned(), (200, REPLY.to_owned()));
        let (core, _scratch, session) = hub(Some(catalogue));
        switch(&core, &session, 2, true);
        lookup(&core, &session, 3, false).await.unwrap();
        let list = call(&core, &session, "curation.list", json!({})).unwrap();
        let proposal = list["proposals"][0].clone();
        let answer = |byte: u8| {
            call(
                &core,
                &session,
                "curation.apply",
                json!({ "type": "confirm", "commandId": CommandId::from(key(byte)), "answers": [{
                    "proposalId": proposal["proposalId"],
                    "mbReleaseGroupId": proposal["candidates"][0]["mbReleaseGroupId"],
                    "fingerprint": proposal["fingerprint"],
                }] }),
            )
        };
        let with_server = |work: &dyn Fn(&ritornel_engine::ServerStore)| {
            let stores = core.stores.read().unwrap();
            work(&stores.as_ref().unwrap().server);
        };
        let id = |byte: u8| ritornel_contract::Id::from_bytes([byte; 16]);
        with_server(&|server| {
            let job = ritornel_engine::NewJob {
                kind: "scan",
                dedupe_key: "main".to_owned(),
                target_kind: "source",
                target: id(0x51),
                params_json: "{}".to_owned(),
                session: None,
            };
            let command = ritornel_engine::Command {
                id: id(0x52),
                fingerprint: ritornel_engine::Fingerprint::of("library.scan", &[1]),
            };
            server.start_job(command, "library.scan", job).unwrap();
            server.claim_job(id(0x53)).unwrap().unwrap();
        });
        let refused = answer(4).unwrap_err();
        assert_eq!(
            (refused.0, refused.1["reason"].clone()),
            (ErrorCode::Unavailable, json!("scan_running"))
        );
        with_server(&|server| {
            let running = server.active_job("scan", "main").unwrap().unwrap();
            server
                .finish_job(running.id, ritornel_engine::JobState::Succeeded, None)
                .unwrap();
        });
        assert_eq!(answer(5).unwrap()["status"], "done");
    }

    #[tokio::test]
    async fn committed_curation_commands_replay_and_reject_mismatch_while_scan_is_running() {
        let catalogue = Arc::new(Recorded::default());
        catalogue
            .replies
            .lock()
            .unwrap()
            .insert(DISC.to_owned(), (200, REPLY.to_owned()));
        let (core, scratch, session) = hub(Some(catalogue));
        // Add a second release so `keep_apart` has two distinct releases to guard.
        let other = scratch.path().join("music/Harbour Strings/Harbour Light");
        std::fs::create_dir_all(&other).unwrap();
        let tags = [
            ("TIT2", "Pier"),
            ("TPE1", "Harbour Strings"),
            ("TALB", "Harbour Light"),
            ("TRCK", "1"),
        ];
        std::fs::write(other.join("01 Pier.aiff"), aiff(90, 9, &tags)).unwrap();
        let sources = call(&core, &session, "sources.list", json!({})).unwrap();
        call(
            &core,
            &session,
            "library.scan",
            json!({
                "commandId": CommandId::from(key(0xc3)),
                "sourceId": sources["sources"][0]["sourceId"],
            }),
        )
        .unwrap();
        core.with_library(|server, library| {
            let job = server
                .claim_job(ritornel_contract::Id::from_bytes([0xb1; 16]))
                .unwrap()
                .unwrap();
            let row = job.id;
            run_scan(job, server, library, ScanSettings::default()).unwrap();
            server
                .finish_job(row, ritornel_engine::JobState::Succeeded, None)
                .unwrap();
        })
        .unwrap();

        switch(&core, &session, 2, true);
        lookup(&core, &session, 3, false).await.unwrap();
        let list = call(&core, &session, "curation.list", json!({})).unwrap();
        let proposal = list["proposals"][0].clone();
        let albums = call(&core, &session, "albums.list", json!({})).unwrap();
        let release_of = |i: usize| {
            let page = call(
                &core,
                &session,
                "albums.get",
                json!({ "ref": albums["items"][i]["ref"] }),
            )
            .unwrap();
            page["releaseId"].clone()
        };
        let release_a = release_of(0);
        let release_b = release_of(1);

        let confirm_params = |byte: u8| {
            json!({
                "type": "confirm",
                "commandId": CommandId::from(key(byte)),
                "answers": [{
                    "proposalId": proposal["proposalId"],
                    "mbReleaseGroupId": proposal["candidates"][0]["mbReleaseGroupId"],
                    "fingerprint": proposal["fingerprint"],
                }]
            })
        };
        let confirmed = call(&core, &session, "curation.apply", confirm_params(10)).unwrap();
        assert_eq!(confirmed["status"], "done");
        let decision_id = confirmed["answers"][0]["decisionId"].clone();

        let undo_params = |byte: u8| {
            json!({
                "type": "undo",
                "commandId": CommandId::from(key(byte)),
                "decisionIds": [decision_id],
            })
        };
        let undone = call(&core, &session, "curation.apply", undo_params(11)).unwrap();
        assert_eq!(undone["status"], "done");

        let apart_params = |byte: u8| {
            json!({
                "type": "keep_apart",
                "commandId": CommandId::from(key(byte)),
                "releaseIds": [release_a, release_b],
            })
        };
        let kept_apart = call(&core, &session, "curation.apply", apart_params(12)).unwrap();
        assert_eq!(kept_apart["status"], "done");

        // Mark a scan job as running.
        let id = |byte: u8| ritornel_contract::Id::from_bytes([byte; 16]);
        {
            let stores = core.stores.read().unwrap();
            let server = &stores.as_ref().unwrap().server;
            let job = ritornel_engine::NewJob {
                kind: "scan",
                dedupe_key: "main".to_owned(),
                target_kind: "source",
                target: id(0x61),
                params_json: "{}".to_owned(),
                session: None,
            };
            let command = ritornel_engine::Command {
                id: id(0x62),
                fingerprint: ritornel_engine::Fingerprint::of("library.scan", &[2]),
            };
            server.start_job(command, "library.scan", job).unwrap();
            server.claim_job(id(0x63)).unwrap().unwrap();
        }

        // Retrying each already-committed command must replay its stored receipt.
        assert_eq!(
            call(&core, &session, "curation.apply", confirm_params(10)).unwrap(),
            confirmed
        );
        assert_eq!(
            call(&core, &session, "curation.apply", undo_params(11)).unwrap(),
            undone
        );
        assert_eq!(
            call(&core, &session, "curation.apply", apart_params(12)).unwrap(),
            kept_apart
        );

        // Reusing a committed commandId with different params must report mismatch,
        // not `scan_running`.
        let mismatch = call(&core, &session, "curation.apply", undo_params(10)).unwrap_err();
        assert_eq!(mismatch.0, ErrorCode::IdempotencyMismatch);

        // Fresh uncommitted commands are still gated by `scan_running`.
        for fresh in [confirm_params(20), undo_params(21), apart_params(22)] {
            let refused = call(&core, &session, "curation.apply", fresh).unwrap_err();
            assert_eq!(
                (refused.0, refused.1["reason"].clone()),
                (ErrorCode::Unavailable, json!("scan_running"))
            );
        }

        // If a committed command has not yet been projected when a retry arrives
        // during a scan, replay reports `accepted` without waking projection
        // over in-flight scan state.
        let library_db = scratch.path().join("data/library.db");
        let unprojected_rev: i64 = {
            let db = rusqlite::Connection::open(&library_db).unwrap();
            db.execute(
                "UPDATE library_meta
                 SET projected_catalog_revision = catalog_revision - 1
                 WHERE id = 1",
                [],
            )
            .unwrap();
            db.query_row(
                "SELECT projected_catalog_revision FROM library_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        let pending = call(&core, &session, "curation.apply", apart_params(12)).unwrap();
        assert_eq!(pending["status"], "accepted");
        assert_eq!(pending["answers"], kept_apart["answers"]);
        let rev_after: i64 = {
            let db = rusqlite::Connection::open(&library_db).unwrap();
            db.query_row(
                "SELECT projected_catalog_revision FROM library_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(rev_after, unprojected_rev);
    }

    #[tokio::test]
    async fn metadata_edit_is_kept_replayed_and_withdrawn() {
        let (core, _scratch, session) = hub(None);
        let found = call(
            &core,
            &session,
            "library.search",
            json!({ "text": "A Song" }),
        )
        .unwrap();
        let track = found["tracks"][0]["trackId"].clone();
        let title = |track: &serde_json::Value| {
            let got = call(&core, &session, "tracks.get", json!({ "trackId": track })).unwrap();
            got["title"].clone()
        };
        let edit = |byte: u8, body: serde_json::Value| {
            let mut params = json!({
                "commandId": CommandId::from(key(byte)),
                "target": { "type": "track", "trackId": track },
                "field": "title",
            });
            params
                .as_object_mut()
                .unwrap()
                .extend(body.as_object().unwrap().clone());
            call(&core, &session, "library.editMetadata", params)
        };
        let set = edit(0x60, json!({ "value": "Edited" })).unwrap();
        assert_eq!(
            (set["status"].clone(), set["projected"].clone()),
            (json!("done"), json!(true))
        );
        assert_eq!(title(&track), "Edited");
        // The same command again is answered from its receipt.
        assert_eq!(edit(0x60, json!({ "value": "Edited" })).unwrap(), set);
        let reused = edit(0x60, json!({ "value": "Other" })).unwrap_err();
        assert_eq!(reused.0, ErrorCode::IdempotencyMismatch);
        // A misspelt value is refused, never read as a withdrawal.
        assert_eq!(
            edit(0x61, json!({ "vale": "x" })).unwrap_err().0,
            ErrorCode::Invalid
        );
        assert_eq!(title(&track), "Edited");
        let wrong = call(
            &core,
            &session,
            "library.editMetadata",
            json!({ "commandId": CommandId::from(key(0x62)),
                    "target": { "type": "track", "trackId": track }, "field": "name",
                    "value": "x" }),
        );
        assert_eq!(wrong.unwrap_err().0, ErrorCode::Invalid);
        // A forgotten value is refused, never read as a withdrawal.
        assert_eq!(edit(0x65, json!({})).unwrap_err().0, ErrorCode::Invalid);
        assert_eq!(title(&track), "Edited");
        let withdrawn = edit(0x63, json!({ "value": null })).unwrap();
        assert_eq!(withdrawn["status"], "done");
        assert_eq!(title(&track), "A Song");
        let again = edit(0x64, json!({ "value": null })).unwrap_err();
        assert_eq!(again.0, ErrorCode::NotFound);
    }

    #[test]
    fn metadata_edit_not_yet_shown_is_accepted() {
        let written = ritornel_engine::Written {
            revision: 4,
            catalog_revision: 5,
            result_json: "4".to_owned(),
            replayed: false,
            touched: ritornel_engine::InvalidationSet::NONE,
        };
        let pending = ritornel_engine::ProjectedWrite {
            written,
            projected: false,
            projected_catalog_revision: 4,
        };
        let receipt = super::edit_receipt(CommandId::from(key(1)), &pending);
        assert_eq!(receipt.status, super::ReceiptStatus::Accepted);
        assert_eq!(
            (
                receipt.library_revision,
                receipt.catalog_revision,
                receipt.projected
            ),
            (Some(4), Some(5), Some(false))
        );
    }

    #[test]
    fn stale_plan_is_refused_as_plan_stale() {
        let err = super::answer_refused(ritornel_engine::Error::PlanStale);
        assert_eq!(err.data.code, ErrorCode::PlanStale);
    }
}

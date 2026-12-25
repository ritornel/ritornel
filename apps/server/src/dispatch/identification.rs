//! The identification calls: which album each release is, what a listener
//! decides about that, and whether the hub looks albums up by itself. See
//! docs/internals/identification.md.

use std::sync::Arc;

use ritornel_contract::methods::{
    IdentificationChoose, IdentificationRefuse, IdentificationUndo, Method,
};
use ritornel_contract::{
    ChooseMode, CommandId, ErrorCode, ErrorReason, IdentificationChooseParams, IdentificationList,
    IdentificationListParams, IdentificationRefuseParams, IdentificationUndoParams, MatchChosen,
    MatchRefused, MatchUndone, NamedId, Receipt, RpcError,
};
use ritornel_engine::credit_sources::store;
use ritornel_engine::identification::{Decided, Identifier, Undone, matched};
use ritornel_engine::{LibraryStore, WriteRequest, Written};

use super::corrections::{musicbrainz_off, stored};
use super::playback::refused;
use super::{Core, Stores, command_write, revision};
use crate::session::Session;

fn match_refused(error: ritornel_engine::Error) -> RpcError {
    match error {
        ritornel_engine::Error::PlanStale => RpcError::new(
            ErrorCode::PlanStale,
            "the release has changed since it was listed: list it again",
        ),
        ritornel_engine::Error::AlreadyChosen => RpcError::new(
            ErrorCode::Conflict,
            "that album is chosen for the release already",
        )
        .with_reason(ErrorReason::AlreadyChosen),
        other => refused(other),
    }
}

/// What a call names. The services' IDs are compared as they write
/// them, which is without capitals.
fn identifier(of: &NamedId) -> Identifier {
    Identifier {
        scheme: of.scheme.clone(),
        value: of.value.to_ascii_lowercase(),
    }
}

/// The result of a choice to keep with the write. `misfit` is why a release
/// that was looked up does not fit.
fn chosen(
    key: CommandId,
    misfit: Option<&'static str>,
) -> impl FnOnce(i64, Decided) -> String + Send + 'static {
    move |rev, choice| {
        let done = MatchChosen {
            receipt: Receipt::done(key, Some(revision(rev))),
            decision_id: choice.id.into(),
            release: matched(choice.release),
            misfit: misfit.map(str::to_owned),
        };
        serde_json::to_string(&done).unwrap_or_default()
    }
}

impl Core {
    /// `identification.list`: one page of what was found and decided, and
    /// whether the hub looks albums up by itself.
    pub(super) fn identification_list(
        &self,
        stores: &Stores,
        params: &IdentificationListParams,
    ) -> Result<IdentificationList, RpcError> {
        let lookups = self.services.online.is_some();
        self.library(stores, |library| {
            library.identifications(params, lookups).map_err(refused)
        })
    }

    /// `identification.choose`: a release is this album. One that is listed is
    /// accepted without a request. One to look up is looked up once, so a call
    /// sent again meanwhile waits, and is answered from the receipt.
    pub(super) async fn identification_choose_async(
        self: &Arc<Self>,
        session: &Session,
        params: IdentificationChooseParams,
    ) -> Result<MatchChosen, RpcError> {
        let key = params.command_id;
        let request = command_write::<IdentificationChoose>(key, &params, session)?;
        let edition = identifier(&params.named);
        let shown = (params.release_id.into(), params.seen);
        if params.mode == ChooseMode::Accept {
            let accept = move |library: &LibraryStore| {
                library.accept_match(request, shown, edition, chosen(key, None))
            };
            return self.keep_choice(accept).await;
        }
        if let Some(done) = self.choice_made(&request).await? {
            return Ok(done);
        }
        if self.services.musicbrainz_off {
            return Err(musicbrainz_off());
        }
        if self.services.catalogue.is_none() {
            return Err(RpcError::not_built("MusicBrainz"));
        }
        let Some(online) = self.services.online.clone() else {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "online lookups are off on this server, so only a release that is listed can be \
                 chosen",
            )
            .with_reason(ErrorReason::LookupsOff));
        };
        if !online.takes(&ritornel_source::ExternalId::new(
            &edition.scheme,
            &edition.value,
        )) {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "name the release to choose by its MusicBrainz release ID",
            ));
        }
        let _one_at_a_time = self.lookup.lock().await;
        if let Some(done) = self.choice_made(&request).await? {
            return Ok(done);
        }
        let (release, seen) = shown.clone();
        let evidence = self
            .lookup_library_async(move |library| {
                library.evidence_of(release, &seen).map_err(match_refused)
            })
            .await?;
        let (said, found) = online.named(&edition, &evidence).await.map_err(|error| {
            let message = format!("the release could not be looked up: {error}");
            RpcError::new(ErrorCode::Unavailable, message)
        })?;
        // It says who made the release too.
        self.lookup_library_async(move |library| store(library, said).map_err(match_refused))
            .await?;
        // That stays, also when nothing is chosen.
        self.crediting().wake();
        let (named, misfit) = found.ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                "MusicBrainz has no release with that ID",
            )
        })?;
        let finish = chosen(key, misfit.map(|misfit| misfit.name()));
        self.keep_choice(move |library| library.choose_match(request, shown, named, finish))
            .await
    }

    /// What this command chose, if it was carried out before.
    async fn choice_made(
        self: &Arc<Self>,
        request: &WriteRequest,
    ) -> Result<Option<MatchChosen>, RpcError> {
        let command = request.command;
        let replay = move |library: &LibraryStore| {
            let done = command.map(|command| library.replay(&command)).transpose();
            done.map(Option::flatten).map_err(refused)
        };
        let done = self.lookup_library_async(replay).await?;
        done.map(|done| stored(IdentificationChoose::NAME, &done.result_json))
            .transpose()
    }

    async fn keep_choice<F>(self: &Arc<Self>, keep: F) -> Result<MatchChosen, RpcError>
    where
        F: FnOnce(&LibraryStore) -> Result<Written, ritornel_engine::Error> + Send + 'static,
    {
        let written = self
            .lookup_library_async(move |library| keep(library).map_err(match_refused))
            .await?;
        self.identifying().wake();
        stored(IdentificationChoose::NAME, &written.result_json)
    }

    /// `identification.refuse`: a release is not the album listed for it.
    pub(super) fn identification_refuse(
        &self,
        stores: &Stores,
        session: &Session,
        params: &IdentificationRefuseParams,
    ) -> Result<MatchRefused, RpcError> {
        let key = params.command_id;
        let request = command_write::<IdentificationRefuse>(key, params, session)?;
        let edition = identifier(&params.named);
        let shown = (params.release_id.into(), params.seen.clone());
        let finish = move |rev, refusal: Decided| {
            let done = MatchRefused {
                receipt: Receipt::done(key, Some(revision(rev))),
                decision_id: refusal.id.into(),
                release: matched(refusal.release),
            };
            serde_json::to_string(&done).unwrap_or_default()
        };
        let written = self.library(stores, |library| {
            library
                .refuse_match(request, shown, edition, finish)
                .map_err(match_refused)
        })?;
        self.identifying().wake();
        stored(IdentificationRefuse::NAME, &written.result_json)
    }

    /// `identification.undo`: takes a choice or a refusal back.
    pub(super) fn identification_undo(
        &self,
        stores: &Stores,
        session: &Session,
        params: &IdentificationUndoParams,
    ) -> Result<MatchUndone, RpcError> {
        let key = params.command_id;
        let request = command_write::<IdentificationUndo>(key, params, session)?;
        let decision = params.decision_id.into();
        let finish = move |rev, undo: Undone| {
            let done = MatchUndone {
                receipt: Receipt::done(key, Some(revision(rev))),
                decision_id: undo.id.into(),
                undoes_decision_id: undo.undoes.into(),
                title: undo.title,
            };
            serde_json::to_string(&done).unwrap_or_default()
        };
        let written = self.library(stores, |library| {
            library
                .undo_match_decision(request, decision, finish)
                .map_err(match_refused)
        })?;
        self.identifying().wake();
        stored(IdentificationUndo::NAME, &written.result_json)
    }
}

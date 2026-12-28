//! The identification calls: which album each release is, what a listener
//! decides about that and picks from, and whether the hub looks albums up by
//! itself. See
//! docs/internals/identification.md.

use std::sync::Arc;

use ritornel_contract::methods::{
    IdentificationChoose, IdentificationRefuse, IdentificationUndo, Method,
};
use ritornel_contract::{
    AlbumCandidates, ChooseMode, CommandId, ErrorCode, ErrorReason, IdentificationChooseParams,
    IdentificationCompareParams, IdentificationEditionsParams, IdentificationList,
    IdentificationListParams, IdentificationRefuseParams, IdentificationSearchParams,
    IdentificationUndoParams, MatchChosen, MatchComparisons, MatchRefused, MatchUndone, NamedId,
    Receipt, RpcError,
};
use ritornel_engine::credit_sources::{external, store};
use ritornel_engine::identification::{Decided, Identifier, Policy, Undone, matched};
use ritornel_engine::match_candidates::{About, held};
use ritornel_engine::{LibraryStore, WriteRequest, Written};

use super::album_credits::address;
use super::corrections::{musicbrainz_off, stored};
use super::playback::refused;
use super::{Core, Stores, command_write, revision};
use crate::identifying::{Online, open};
use crate::reconciler::Stage;
use crate::session::Session;

/// The most characters of a name that is searched for.
const MOST_SEARCHED: usize = 200;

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

/// Why MusicBrainz gave a listener who waits no answer. When it was busy, the
/// same call may do later, and how much later is said where it is known.
fn unanswered(error: ritornel_source::Error) -> RpcError {
    let message = format!("MusicBrainz could not be asked: {error}");
    let failed = RpcError::new(ErrorCode::Unavailable, message);
    if !error.is_busy() {
        return failed;
    }
    let failed = failed.with_reason(ErrorReason::Busy);
    let wait = error.retry_after().map(|wait| wait.as_millis());
    match wait.and_then(|wait| u64::try_from(wait).ok()) {
        Some(wait) => failed.with_detail("retryAfterMs", wait),
        None => failed,
    }
}

/// What a call names, as its service writes it.
fn identifier(of: &NamedId) -> Identifier {
    Identifier::given(&of.scheme, &of.value)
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
        let lookups = self.services.providers.online.is_some();
        self.library(stores, |library| {
            if let Some(release) = params.release_id {
                open(self, library, release.into()).map_err(refused)?;
            }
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
        let online = self.lookups_on("only a release that is listed can be chosen")?;
        if !online.takes(&external(&edition)) {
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
        let looked_up = online.named(&edition, &evidence).await;
        let (said, found) = looked_up.map_err(unanswered)?;
        // It says who made the release too.
        self.lookup_library_async(move |library| store(library, said).map_err(match_refused))
            .await?;
        // That stays, also when nothing is chosen.
        self.reconciler().wake(Stage::Credits);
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

    /// What asks MusicBrainz, unless this run or this build does not. `so` says
    /// what a listener is left with while lookups are off.
    fn lookups_on(&self, so: &str) -> Result<Online, RpcError> {
        if self.services.providers.musicbrainz_off {
            return Err(musicbrainz_off());
        }
        if self.services.providers.catalogue.is_none() {
            return Err(RpcError::not_built("MusicBrainz"));
        }
        self.services.providers.online.clone().ok_or_else(|| {
            let why = format!("online lookups are off on this server, so {so}");
            RpcError::new(ErrorCode::Unavailable, why).with_reason(ErrorReason::LookupsOff)
        })
    }

    /// `identification.compare`: a release beside what was found for it. It asks
    /// nobody, so it answers with lookups off too.
    pub(super) fn identification_compare(
        &self,
        stores: &Stores,
        params: &IdentificationCompareParams,
    ) -> Result<MatchComparisons, RpcError> {
        let found = self.library(stores, |library| {
            library
                .held_matches(params.release_id.into())
                .map_err(refused)
        })?;
        let compared = match self.services.policy.as_deref() {
            Some(policy) => held(found, policy, address),
            None => {
                let shipped = Policy::shipped();
                let shipped = shipped
                    .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
                held(found, &shipped, address)
            }
        };
        Ok(compared)
    }

    /// `identification.search`: the albums at MusicBrainz that a release may be.
    pub(super) async fn identification_search_async(
        self: &Arc<Self>,
        params: IdentificationSearchParams,
    ) -> Result<AlbumCandidates, RpcError> {
        let names = (params.artist, params.title);
        let is_long = |name: &String| name.chars().nth(MOST_SEARCHED).is_some();
        if names.0.iter().chain(&names.1).any(is_long) {
            let why = format!("a name to search for has {MOST_SEARCHED} characters at most");
            return Err(RpcError::new(ErrorCode::Invalid, why));
        }
        let online = self.lookups_on("no album can be searched for")?;
        let files = self.files_of(params.release_id.into()).await?;
        let found = online.search(&files.evidence, names).await;
        found.map_err(unanswered)?.ok_or_else(|| {
            let why = "name an artist or a title: the release's files say neither";
            RpcError::new(ErrorCode::Invalid, why)
        })
    }

    /// `identification.editions`: a release beside the editions of an album at
    /// MusicBrainz.
    pub(super) async fn identification_editions_async(
        self: &Arc<Self>,
        params: IdentificationEditionsParams,
    ) -> Result<MatchComparisons, RpcError> {
        let online = self.lookups_on("no editions can be listed")?;
        let album = identifier(&params.album);
        if !online.takes_album(&external(&album)) {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "name the album by its MusicBrainz release group ID",
            ));
        }
        let files = self.files_of(params.release_id.into()).await?;
        let offset = params.offset.unwrap_or_default();
        let listed = online.editions(&files, &album, offset).await;
        listed.map_err(unanswered)?.ok_or_else(|| {
            RpcError::new(ErrorCode::NotFound, "MusicBrainz has no album with that ID")
        })
    }

    /// What the files of a release say, and its match.
    async fn files_of(self: &Arc<Self>, release: ritornel_engine::Id) -> Result<About, RpcError> {
        self.lookup_library_async(move |library| library.evidence_about(release).map_err(refused))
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
        self.reconciler().wake(Stage::Identification);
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
        self.reconciler().wake(Stage::Identification);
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
        self.reconciler().wake(Stage::Identification);
        stored(IdentificationUndo::NAME, &written.result_json)
    }
}

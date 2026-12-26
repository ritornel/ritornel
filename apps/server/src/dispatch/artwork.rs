//! The calls by which a listener chooses an album's cover. See "The listener's
//! choice" in docs/internals/artwork.md.

use ritornel_contract::methods::{ArtworkChoose, ArtworkLook, ArtworkUndo, Method};
use ritornel_contract::{
    AlbumGetParams, AlbumRef, ArtworkChoice, ArtworkChooseParams, ArtworkChosen, ArtworkInForce,
    ArtworkKeyProgress, ArtworkLookParams, ArtworkLookResult, ArtworkOffers, ArtworkTile,
    ArtworkTileKind, ArtworkTileSource, ArtworkUndoParams, ArtworkUndone, ErrorCode, ErrorReason,
    Event, Id, LibraryChange, LibraryEvent, Receipt, RpcError,
};
use ritornel_engine::artwork::CoverChoice;
use ritornel_engine::cover_tiles::{Tile, TileSource};
use ritornel_engine::covers::CoverError;
use ritornel_engine::{LibraryStore, WriteRequest, Written};

use super::corrections::stored;
use super::pages::not_found;
use super::playback::refused;
use super::{Core, Stores, command_write, revision};
use crate::artwork::{Chooser, chooser, start_look};
use crate::session::Session;

fn cover_refused(error: ritornel_engine::Error) -> RpcError {
    match error {
        ritornel_engine::Error::PlanStale => RpcError::new(
            ErrorCode::PlanStale,
            "the album's covers have changed since they were read: read them again",
        ),
        ritornel_engine::Error::AlreadyChosen => RpcError::new(
            ErrorCode::Conflict,
            "that is what is chosen for the album already",
        )
        .with_reason(ErrorReason::AlreadyChosen),
        other => refused(other),
    }
}

fn unreadable(error: CoverError) -> RpcError {
    match error {
        CoverError::Engine(error) => cover_refused(error),
        error => RpcError::new(ErrorCode::Internal, error.to_string()),
    }
}

impl Core {
    /// `artwork.offers`: the covers that one album can show.
    pub(super) fn artwork_offers(
        &self,
        stores: &Stores,
        params: &AlbumGetParams,
    ) -> Result<ArtworkOffers, RpcError> {
        let found = self.library(stores, |library| {
            chooser(self, stores.server(), library, params.album).map_err(unreadable)
        })?;
        let Chooser {
            choices,
            tiles,
            keys,
            pick_state,
        } = found.ok_or_else(|| not_found("album"))?;
        let name = |key: &str| self.services.lookups.name_of(key).to_owned();
        let source = |of: TileSource| ArtworkTileSource {
            name: name(&of.key),
            key: of.key,
            edition_unsure: of.edition_unsure,
            credit: of.credit,
            credit_url: of.credit_url,
        };
        let tile = |of: Tile| ArtworkTile {
            tile_id: of.id,
            kind: match of.pick {
                None => ArtworkTileKind::Own,
                Some(_) => ArtworkTileKind::Found,
            },
            sources: of.sources.into_iter().map(source).collect(),
            image_id: of.picture.as_ref().map(|picture| picture.art.into()),
            width: of.picture.as_ref().and_then(|picture| picture.width),
            height: of.picture.as_ref().and_then(|picture| picture.height),
            cassette_only: of.cassette_only,
            is_automatic: of.is_automatic,
            is_chosen: of.is_chosen,
        };
        let keys = keys
            .into_iter()
            .map(|(source, kind, state)| ArtworkKeyProgress {
                name: name(&source),
                source,
                asked_by: kind.name().to_owned(),
                state,
            });
        Ok(ArtworkOffers {
            release_id: choices.record.of.release.into(),
            seen: tiles.seen,
            tiles: tiles.tiles.into_iter().map(tile).collect(),
            keys: keys.collect(),
            in_force: match &choices.chosen {
                Some(chosen) if chosen.picked.is_some() => ArtworkInForce::Picked,
                Some(_) => ArtworkInForce::None,
                None if choices.own.is_some() => ArtworkInForce::Own,
                None => ArtworkInForce::Automatic,
            },
            decision_id: choices.chosen.map(|chosen| chosen.id.into()),
            pick_state,
            library_revision: choices.library_revision,
        })
    }

    /// `artwork.look`: has every service asked about one album. Its state is read
    /// with `artwork.offers`.
    pub(super) fn artwork_look(
        &self,
        stores: &Stores,
        session: &Session,
        params: &ArtworkLookParams,
    ) -> Result<ArtworkLookResult, RpcError> {
        // It keeps nothing for the command: sent again, it joins the look under way.
        let _ = command_write::<ArtworkLook>(params.command_id, params, session)?;
        let release = AlbumRef::Release {
            id: params.release_id,
        };
        self.library(stores, |library| {
            let choices = library.cover_choices(release).map_err(refused)?;
            let of = choices.ok_or_else(|| not_found("album"))?.record.of.release;
            Ok(ArtworkLookResult {
                receipt: Receipt::done(params.command_id, None),
                release_id: of.into(),
                looking: start_look(self, library, of).map_err(refused)?,
            })
        })
    }

    /// `artwork.choose`: what one release shows from now on.
    pub(super) fn artwork_choose(
        &self,
        stores: &Stores,
        session: &Session,
        params: &ArtworkChooseParams,
    ) -> Result<ArtworkChosen, RpcError> {
        let key = params.command_id;
        let request = command_write::<ArtworkChoose>(key, params, session)?;
        let finish = move |rev, decision: Id| {
            let done = ArtworkChosen {
                receipt: Receipt::done(key, Some(revision(rev))),
                decision_id: decision.into(),
            };
            serde_json::to_string(&done).unwrap_or_default()
        };
        let written = self.library(stores, |library| {
            if let Some(done) = done_before(library, &request)? {
                return Ok(done);
            }
            let release = params.release_id.into();
            let shown = self.as_shown(stores, library, &[release], &params.seen)?;
            let choice = match &params.choice {
                ArtworkChoice::None {} => CoverChoice::Nothing,
                ArtworkChoice::Automatic {} => CoverChoice::Automatic,
                ArtworkChoice::Tile { tile_id } => {
                    let mut tiles = shown.tiles.tiles.iter();
                    let tile = tiles.find(|tile| tile.id == *tile_id).ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "the album has no such tile")
                    })?;
                    match &tile.pick {
                        Some(pick) => CoverChoice::Picture(pick.clone()),
                        // The files' own art shows once nothing is chosen.
                        None => CoverChoice::Automatic,
                    }
                }
            };
            self.while_shown(stores, library, &shown, || {
                let seen = (release, shown.choices.seen.clone());
                let automatic = shown.tiles.automatic.clone();
                library.choose_cover(request, seen, choice, automatic, finish)
            })
        })?;
        stored(ArtworkChoose::NAME, &written.result_json)
    }

    /// `artwork.undo`: takes back what `artwork.choose` did.
    pub(super) fn artwork_undo(
        &self,
        stores: &Stores,
        session: &Session,
        params: &ArtworkUndoParams,
    ) -> Result<ArtworkUndone, RpcError> {
        let key = params.command_id;
        let request = command_write::<ArtworkUndo>(key, params, session)?;
        let finish = move |rev| {
            let done = ArtworkUndone {
                receipt: Receipt::done(key, Some(revision(rev))),
            };
            serde_json::to_string(&done).unwrap_or_default()
        };
        let written = self.library(stores, |library| {
            if let Some(done) = done_before(library, &request)? {
                return Ok(done);
            }
            let decision = params.decision_id.into();
            let releases = library.releases_of_cover_choice(decision);
            let releases = releases.map_err(cover_refused)?;
            let shown = self.as_shown(stores, library, &releases, &params.seen)?;
            self.while_shown(stores, library, &shown, || {
                let release = shown.choices.record.of.release;
                let seen = (release, shown.choices.seen.clone());
                let automatic = shown.tiles.automatic.clone();
                library.undo_cover_choice(request, decision, seen, automatic, finish)
            })
        })?;
        stored(ArtworkUndo::NAME, &written.result_json)
    }

    /// What the listener was shown of one of these releases, if it still is that. A
    /// choice may be about files that are on several by now, or on none.
    fn as_shown(
        &self,
        stores: &Stores,
        library: &LibraryStore,
        releases: &[Id],
        seen: &str,
    ) -> Result<Chooser, RpcError> {
        let mut is_there = releases.is_empty();
        for release in releases {
            let album = AlbumRef::Release {
                id: (*release).into(),
            };
            let shown = chooser(self, stores.server(), library, album).map_err(unreadable)?;
            is_there |= shown.is_some();
            if let Some(shown) = shown.filter(|shown| shown.tiles.seen == seen) {
                return Ok(shown);
            }
        }
        if !is_there {
            return Err(not_found("album"));
        }
        Err(cover_refused(ritornel_engine::Error::PlanStale))
    }

    /// Runs a write that may have any of the pictures show that the listener saw. One
    /// that the cache lost meanwhile makes what they saw stale.
    fn while_shown(
        &self,
        stores: &Stores,
        library: &LibraryStore,
        shown: &Chooser,
        write: impl FnOnce() -> Result<Written, ritornel_engine::Error>,
    ) -> Result<Written, RpcError> {
        let pictures = shown.choices.pictures.values().map(|of| of.hash);
        let pictures: Vec<_> = pictures.collect();
        let covers = self.covers();
        let written = covers.while_held(library, stores.server(), &pictures, write);
        let written = written.map_err(unreadable)?;
        written.ok_or_else(|| cover_refused(ritornel_engine::Error::PlanStale))
    }

    /// Tells every subscribed session that what `artwork.offers` gives is another for
    /// an album that is looked at. Nothing in the server goes by it.
    pub(crate) fn offers_changed(&self, library: u64, catalog: u64) {
        self.publish(&Event::Library(LibraryEvent {
            library_revision: library,
            catalog_revision: catalog,
            changed: vec![LibraryChange::ArtworkOffers],
        }));
    }
}

/// What this command did, if it was carried out before.
fn done_before(
    library: &LibraryStore,
    request: &WriteRequest,
) -> Result<Option<Written>, RpcError> {
    let Some(command) = &request.command else {
        return Ok(None);
    };
    library.replay(command).map_err(refused)
}

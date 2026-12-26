//! The calls by which a listener chooses an album's cover. See "The listener's
//! choice" in docs/internals/artwork.md.

use ritornel_contract::methods::{ArtworkChoose, ArtworkLook, ArtworkUndo, Method};
use ritornel_contract::{
    AlbumRef, ArtworkChoice, ArtworkChooseParams, ArtworkChosen, ArtworkInForce,
    ArtworkKeyProgress, ArtworkLookParams, ArtworkLookResult, ArtworkOffers, ArtworkOffersParams,
    ArtworkSubject, ArtworkTarget, ArtworkTile, ArtworkTileKind, ArtworkTileSource,
    ArtworkUndoParams, ErrorCode, ErrorReason, Event, Id, LibraryChange, LibraryEvent, Receipt,
    RpcError,
};
use ritornel_engine::artwork::{CoverChoice, OfferId};
use ritornel_engine::cover_tiles::{Tile, TileSource};
use ritornel_engine::covers::CoverError;
use ritornel_engine::{LibraryStore, WriteRequest, Written};
use tracing::warn;

use super::corrections::stored;
use super::pages::not_found;
use super::playback::refused;
use super::{Core, Stores, command_write, revision};
use crate::artwork::{Chooser, chooser, start_look};
use crate::session::Session;

/// The cover that shows without a choice, after the `seen` that it goes by.
type Automatic = (String, OfferId);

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
        params: &ArtworkOffersParams,
    ) -> Result<ArtworkOffers, RpcError> {
        let ArtworkSubject::AlbumCover { album } = params.subject;
        let found = self.library(stores, |library| {
            chooser(self, stores.server(), library, album).map_err(unreadable)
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
            target: ArtworkTarget::AlbumCover {
                release_id: choices.record.of.release.into(),
            }
            .into(),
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
        let ArtworkTarget::AlbumCover { release_id } = params.target;
        self.library(stores, |library| {
            let record = library.cover_record(release_id.into()).map_err(refused)?;
            let of = record.ok_or_else(|| not_found("album"))?.of.release;
            Ok(ArtworkLookResult {
                receipt: Receipt::done(params.command_id, None),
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
        let ArtworkTarget::AlbumCover { release_id } = params.target;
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
            let album = AlbumRef::Release { id: release_id };
            let shown = chooser(self, stores.server(), library, album).map_err(unreadable)?;
            let shown = shown.ok_or_else(|| not_found("album"))?;
            if shown.tiles.seen != params.seen {
                return Err(cover_refused(ritornel_engine::Error::PlanStale));
            }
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
            // It may have any of the pictures show that the listener saw. One that the
            // cache lost meanwhile makes what they saw stale.
            let pictures: Vec<_> = shown.choices.pictures.values().map(|of| of.hash).collect();
            let covers = self.covers();
            let written = covers.while_held(library, stores.server(), &pictures, || {
                let seen = (release_id.into(), shown.choices.seen);
                library.choose_cover(request, seen, choice, shown.tiles.automatic, finish)
            });
            let written = written.map_err(unreadable)?;
            written.ok_or_else(|| cover_refused(ritornel_engine::Error::PlanStale))
        })?;
        stored(ArtworkChoose::NAME, &written.result_json)
    }

    /// `artwork.undo`: takes back what `artwork.choose` did.
    pub(super) fn artwork_undo(
        &self,
        stores: &Stores,
        session: &Session,
        params: &ArtworkUndoParams,
    ) -> Result<Receipt, RpcError> {
        let key = params.command_id;
        let request = command_write::<ArtworkUndo>(key, params, session)?;
        let finish = move |rev| {
            let done = Receipt::done(key, Some(revision(rev)));
            serde_json::to_string(&done).unwrap_or_default()
        };
        let written = self.library(stores, |library| {
            if let Some(done) = done_before(library, &request)? {
                return Ok(done);
            }
            let decision = params.decision_id.into();
            let covers = self.covers();
            let undone = loop {
                let (automatic, pictures) = self.automatic_after(stores, library, decision)?;
                let undone = covers.while_held(library, stores.server(), &pictures, || {
                    library.undo_cover_choice(request, decision, automatic, finish)
                });
                // The cache had lost one, which the library does not name any more.
                if let Some(undone) = undone.map_err(unreadable)? {
                    break undone;
                }
            };
            if let Err(error) = covers.show_held_picks(library, stores.server()) {
                warn!(%error, "a cover that was put back is to be downloaded again");
            }
            Ok(undone)
        })?;
        stored(ArtworkUndo::NAME, &written.result_json)
    }

    /// The automatic cover of each release that this decision is about, with the `seen`
    /// that it goes by, and the hashes of those pictures. The files of a choice may be on
    /// several releases by now, or on none.
    fn automatic_after(
        &self,
        stores: &Stores,
        library: &LibraryStore,
        decision: Id,
    ) -> Result<(Vec<Automatic>, Vec<[u8; 32]>), RpcError> {
        let releases = library.releases_of_cover_choice(decision);
        let (mut automatic, mut pictures) = (Vec::new(), Vec::new());
        for release in releases.map_err(cover_refused)? {
            let album = AlbumRef::Release { id: release.into() };
            let found = chooser(self, stores.server(), library, album).map_err(unreadable)?;
            let Some(Chooser { choices, tiles, .. }) = found else {
                continue;
            };
            if let Some(offer) = tiles.automatic {
                let of = (offer.by.clone(), offer.reference.clone());
                pictures.extend(choices.pictures.get(&of).map(|of| of.hash));
                automatic.push((choices.seen, offer));
            }
        }
        Ok((automatic, pictures))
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

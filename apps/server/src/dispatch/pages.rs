//! `artist.get` and `album.get`: the reads of an artist's page and an
//! album's that are one entity each. Their lists are views. See
//! `ritornel_contract`'s `pages` module. And `library.search`, which holds
//! no view either.

use ritornel_contract::{
    AlbumGetParams, AlbumPage, ArtColor, ArtistGetParams, ArtistPage, ErrorCode, Id,
    MAX_SEARCH_RESULTS, RpcError, SearchParams, SearchResults,
};
use ritornel_engine::LibraryStore;
use tracing::debug;

use super::{Core, Stores};

fn failed(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorCode::Internal, error.to_string())
}

fn not_found(what: &str) -> RpcError {
    RpcError::new(
        ErrorCode::NotFound,
        format!("the library has no such {what}"),
    )
}

impl Core {
    /// The colour of a picture: from the cover cache, or from a cover of it
    /// already made, which is small. Working it out from the picture's
    /// source reads a file and decodes it whole, so that is left to a cover
    /// thread, which keeps it for the next read of the page, and this page
    /// is drawn without it. A picture that cannot be read has none.
    fn art_color(
        &self,
        stores: &Stores,
        library: &LibraryStore,
        art: Option<Id>,
    ) -> Option<ArtColor> {
        let art = art?;
        if let Some(known) = self.covers.quick_color(art) {
            return known;
        }
        let sources = library.picture_sources(art).ok()?;
        let roots = stores.server.roots().ok()?;
        let covers = self.covers.clone();
        self.cover_pool
            .submit(move || {
                let started = std::time::Instant::now();
                let color = covers.color_from(art, &roots, &sources);
                debug!(
                    art = %art,
                    found = color.is_ok(),
                    ms = started.elapsed().as_secs_f64() * 1000.0,
                    "worked out a cover's colour"
                );
            })
            .keep();
        None
    }

    pub(super) fn artist_get(
        &self,
        stores: &Stores,
        params: &ArtistGetParams,
    ) -> Result<ArtistPage, RpcError> {
        Self::library(stores, |library| {
            let (artist, revision) = library
                .artist_row(params.artist_id)
                .map_err(failed)?
                .ok_or_else(|| not_found("artist"))?;
            let art_color = self.art_color(stores, library, artist.art_id);
            Ok(ArtistPage {
                artist,
                art_color,
                library_revision: revision,
            })
        })
    }

    pub(super) fn library_search(
        stores: &Stores,
        params: &SearchParams,
    ) -> Result<SearchResults, RpcError> {
        let limit = params.limit.unwrap_or(5);
        if limit > MAX_SEARCH_RESULTS {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                format!("a search answers with at most {MAX_SEARCH_RESULTS} of each kind"),
            ));
        }
        Self::library(stores, |library| {
            let started = std::time::Instant::now();
            let found = library
                .search(&params.text, limit as usize)
                .map_err(failed)?;
            debug!(
                ms = started.elapsed().as_secs_f64() * 1000.0,
                "searched the library"
            );
            Ok(found)
        })
    }

    pub(super) fn album_get(
        &self,
        stores: &Stores,
        params: &AlbumGetParams,
    ) -> Result<AlbumPage, RpcError> {
        Self::library(stores, |library| {
            let mut page = library
                .album_page(params.album)
                .map_err(failed)?
                .ok_or_else(|| not_found("album"))?;
            page.art_color = self.art_color(stores, library, page.tile.art_id);
            Ok(page)
        })
    }
}

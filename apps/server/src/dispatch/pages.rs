//! `artists.get` and `albums.get`: the reads of an artist's page and an
//! album's that are one entity each. Their lists are stateless list
//! queries. See `ritornel_contract`'s `pages` module, and `library.search`,
//! which is stateless as well.

use std::sync::Arc;

use ritornel_contract::{
    AlbumGetParams, AlbumPage, ArtistGetParams, ArtistPage, DominantColor, ErrorCode, Id,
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
    fn dominant_color(
        &self,
        stores: &Stores,
        library: &Arc<LibraryStore>,
        art: Option<Id>,
    ) -> Option<DominantColor> {
        let art = art?;
        if let Ok(Some(color)) = library.image_color(art) {
            return Some(color);
        }
        let known = self.covers.quick_color(art);
        if known == Some(None) {
            return None;
        }
        let library = Arc::downgrade(library);
        let server = Arc::clone(&stores.server);
        let covers = self.covers.clone();
        self.cover_pool.submit_color(art, move || {
            if let Some(library) = library.upgrade()
                && let Err(error) = covers.color(&library, &server, art)
            {
                debug!(%art, %error, "could not store image color");
            }
        });
        known.flatten()
    }

    pub(super) fn artist_get(
        &self,
        stores: &Stores,
        params: &ArtistGetParams,
    ) -> Result<ArtistPage, RpcError> {
        self.library(stores, |library| {
            let (artist, library_revision, catalog_revision) = library
                .artist_row(params.artist_id.into())
                .map_err(failed)?
                .ok_or_else(|| not_found("artist"))?;
            let dominant_color =
                self.dominant_color(stores, library, artist.image_id.map(Into::into));
            Ok(ArtistPage {
                artist,
                dominant_color,
                library_revision,
                catalog_revision,
            })
        })
    }

    pub(super) fn library_search(
        &self,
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
        self.library(stores, |library| {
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
        self.library(stores, |library| {
            let mut page = library
                .album_page(params.album)
                .map_err(failed)?
                .ok_or_else(|| not_found("album"))?;
            page.dominant_color =
                self.dominant_color(stores, library, page.tile.image_id.map(Into::into));
            Ok(page)
        })
    }
}

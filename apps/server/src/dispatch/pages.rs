//! `artists.get` and `albums.get`: the reads of an artist's page and an
//! album's that are one entity each. Their lists are stateless list
//! queries. See `ritornel_contract`'s `pages` module, and `library.search`,
//! which is stateless as well.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use ritornel_contract::{
    AlbumGetParams, AlbumPage, ArtistGetParams, ArtistPage, DominantColor, ErrorCode, Id,
    MAX_SEARCH_RESULTS, RpcError, SearchParams, SearchResults,
};
use ritornel_engine::LibraryStore;
use ritornel_engine::covers::{CachedColor, ColorOutcome};
use tokio::sync::watch as tokio_watch;
use tracing::debug;

use super::artwork::clean_credit;
use super::{Core, Stores};

/// How many missing-colour pictures are fetched per background colour-fill
/// page.
const COLOR_FILL_BATCH: usize = 16;

/// Brief pause between decoded pages so large backfills leave breathing room
/// for disk I/O and interactive writes.
const COLOR_FILL_BATCH_GAP: Duration = Duration::from_millis(10);

/// Minimum interval between `library.db` commits while a background colour-fill
/// pass is running. Measured colours already persist in `{imageId}.color` files,
/// so holding them in memory keeps `library_revision` steady for paging walls
/// and remote playback queries.
const COLOR_FILL_COMMIT_INTERVAL: Duration = Duration::from_secs(10);

fn failed(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorCode::Internal, error.to_string())
}

pub(super) fn not_found(what: &str) -> RpcError {
    RpcError::new(
        ErrorCode::NotFound,
        format!("the library has no such {what}"),
    )
}

impl Core {
    /// The colour of a picture: from `library.db` or the `.color` cache.
    /// Working it out from the picture's source reads a file and decodes it
    /// whole, so that is left to a cover thread, which keeps it for the next
    /// read of the page, and this page is drawn without it. A picture that
    /// cannot be read has none.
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
        let known = self.covers.cached_color(art);
        if known == Some(None) {
            return None;
        }
        let library = Arc::downgrade(library);
        let server = Arc::clone(&stores.server);
        let covers = self.covers.clone();
        #[cfg(test)]
        let page_color_done = self.page_color_notifier();
        self.cover_pool.submit_color(art, move || {
            if let Some(library) = library.upgrade()
                && let Err(error) = covers.color(&library, &server, art)
            {
                debug!(%art, %error, "could not store image color");
            }
            #[cfg(test)]
            page_color_done.send_modify(|done| *done += 1);
        });
        known.flatten()
    }

    pub(super) fn artist_get(
        &self,
        stores: &Stores,
        params: &ArtistGetParams,
    ) -> Result<ArtistPage, RpcError> {
        self.library(stores, |library| {
            let mut page = library
                .artist_page(params.artist_id.into())
                .map_err(failed)?
                .ok_or_else(|| not_found("artist"))?;
            let pictures = [&mut page.portrait_source, &mut page.header_source];
            for of in pictures.into_iter().flatten() {
                clean_credit(&of.source, &mut of.credit);
            }
            page.dominant_color =
                self.dominant_color(stores, library, page.artist.image_id.map(Into::into));
            Ok(page)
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
            if let Some(of) = &mut page.cover_source {
                clean_credit(&of.source, &mut of.credit);
            }
            page.dominant_color =
                self.dominant_color(stores, library, page.tile.image_id.map(Into::into));
            Ok(page)
        })
    }

    /// Low-priority background pass that fills `image.dominant_color` for
    /// pictures stored without one: runs once after startup and again after
    /// each scan or portrait import, pausing during scans and exiting cleanly
    /// on shutdown.
    pub(crate) async fn run_color_fill(self: Arc<Self>) {
        let mut shutdown = self.shutdown_signal();
        let mut skip = HashSet::new();
        loop {
            if self.is_stopping() {
                return;
            }
            if self.fill_color_pass(&mut shutdown, &mut skip).await {
                self.color_fill_passes.send_modify(|passes| *passes += 1);
            }
            if self.is_stopping() {
                return;
            }
            tokio::select! {
                _ = self.color_fill_wake.notified() => {}
                _ = shutdown.changed() => return,
            }
        }
    }

    /// Commits accumulated measured colours in one library transaction.
    async fn flush_pending_colors(self: &Arc<Self>, pending: &mut Vec<(Id, DominantColor)>) {
        if pending.is_empty() {
            return;
        }
        let batch = std::mem::take(pending);
        let core = Arc::clone(self);
        let stored = tokio::task::spawn_blocking(move || {
            core.with_library(|_, library| library.remember_image_colors(batch))
        })
        .await;
        if let Ok(Some(Err(error))) = stored {
            debug!(%error, "could not store filled image colours");
        }
    }

    /// Runs one cursor-ordered sweep over live images lacking a stored colour.
    /// Returns `true` when the sweep reached the end without being interrupted
    /// by shutdown or an active scan.
    async fn fill_color_pass(
        self: &Arc<Self>,
        shutdown: &mut tokio_watch::Receiver<bool>,
        skip: &mut HashSet<Id>,
    ) -> bool {
        let mut after_id = 0_i64;
        let mut pending: Vec<(Id, DominantColor)> = Vec::new();
        let mut last_commit = tokio::time::Instant::now();
        loop {
            if self.is_stopping() {
                self.flush_pending_colors(&mut pending).await;
                return false;
            }
            if self.is_scanning() {
                self.flush_pending_colors(&mut pending).await;
                #[cfg(test)]
                self.note_color_fill_yield();
                return false;
            }
            let page = {
                let core = Arc::clone(self);
                tokio::task::spawn_blocking(move || {
                    let Some(rows) = core.with_library(|_, lib| {
                        lib.images_without_color(after_id, COLOR_FILL_BATCH)
                    }) else {
                        return Ok(None);
                    };
                    let rows = rows?;
                    let mut last_id = after_id;
                    let mut from_cache = Vec::new();
                    let mut cached_skip = Vec::new();
                    let mut to_measure = Vec::new();
                    let count = rows.len();
                    for (row_id, art) in rows {
                        last_id = row_id;
                        match core.covers.cached_color_state(art) {
                            Some(CachedColor::Color(color)) => from_cache.push((art, color)),
                            Some(CachedColor::None | CachedColor::Failed) => cached_skip.push(art),
                            None => to_measure.push(art),
                        }
                    }
                    Ok::<_, ritornel_engine::Error>(Some((
                        count,
                        last_id,
                        from_cache,
                        cached_skip,
                        to_measure,
                    )))
                })
                .await
            };
            let (count, last_id, from_cache, cached_skip, to_measure) = match page {
                Ok(Ok(Some(page))) => page,
                Ok(Ok(None)) => return true,
                Ok(Err(error)) => {
                    debug!(%error, "could not list images without colour");
                    self.flush_pending_colors(&mut pending).await;
                    return false;
                }
                Err(_) => {
                    self.flush_pending_colors(&mut pending).await;
                    return false;
                }
            };
            if count == 0 {
                self.flush_pending_colors(&mut pending).await;
                return true;
            }
            after_id = last_id;
            pending.extend(from_cache);
            skip.extend(cached_skip);
            let full_page = count == COLOR_FILL_BATCH;
            let mut decoded_any = false;

            for art in to_measure {
                if self.is_stopping() {
                    self.flush_pending_colors(&mut pending).await;
                    return false;
                }
                if self.is_scanning() {
                    self.flush_pending_colors(&mut pending).await;
                    #[cfg(test)]
                    self.note_color_fill_yield();
                    return false;
                }
                if skip.contains(&art) {
                    continue;
                }
                let (send, done) = tokio::sync::oneshot::channel();
                let worker = Arc::clone(self);
                let Some(cancel) = self.cover_pool.submit_backfill_color(art, move || {
                    #[cfg(test)]
                    assert!(
                        !worker.color_fill_should_panic(art),
                        "injected background colour fill panic"
                    );
                    let outcome = worker.with_library(|server, library| {
                        worker.covers.measure_color(library, server, art)
                    });
                    let _ = send.send(outcome);
                }) else {
                    if self.is_stopping() {
                        self.flush_pending_colors(&mut pending).await;
                        return false;
                    }
                    continue;
                };
                let outcome = tokio::select! {
                    result = done => {
                        drop(cancel);
                        result
                    }
                    _ = shutdown.changed() => {
                        drop(cancel);
                        self.flush_pending_colors(&mut pending).await;
                        return false;
                    }
                };
                match outcome {
                    Ok(Some(Ok(ColorOutcome::AlreadyStored(_)))) => {}
                    Ok(Some(Ok(ColorOutcome::Measured(color)))) => {
                        decoded_any = true;
                        pending.push((art, color));
                        #[cfg(test)]
                        self.color_fill_after_measure();
                    }
                    Ok(Some(Ok(ColorOutcome::None | ColorOutcome::Failed))) => {
                        decoded_any = true;
                        skip.insert(art);
                    }
                    Ok(Some(Ok(ColorOutcome::NotFound))) => {}
                    Ok(Some(Err(error))) => {
                        debug!(%art, %error, "could not measure image colour");
                    }
                    Ok(None) => return false,
                    Err(_) => {
                        if self.is_stopping() {
                            self.flush_pending_colors(&mut pending).await;
                            return false;
                        }
                        let covers = self.covers.clone();
                        let _ = tokio::task::spawn_blocking(move || covers.mark_color_failed(art))
                            .await;
                        skip.insert(art);
                    }
                }
                if !pending.is_empty() && last_commit.elapsed() >= COLOR_FILL_COMMIT_INTERVAL {
                    self.flush_pending_colors(&mut pending).await;
                    last_commit = tokio::time::Instant::now();
                }
                tokio::task::yield_now().await;
            }

            if !pending.is_empty() && last_commit.elapsed() >= COLOR_FILL_COMMIT_INTERVAL {
                self.flush_pending_colors(&mut pending).await;
                last_commit = tokio::time::Instant::now();
            }

            if full_page && decoded_any && !self.is_stopping() && !self.is_scanning() {
                tokio::select! {
                    _ = tokio::time::sleep(COLOR_FILL_BATCH_GAP) => {}
                    _ = shutdown.changed() => {
                        self.flush_pending_colors(&mut pending).await;
                        return false;
                    }
                }
            }
        }
    }
}

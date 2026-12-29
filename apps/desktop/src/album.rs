//! An album's page: a reading page of 1,400 points, centred, that stays
//! about the album. The banner is the artist's banner to the point
//! (`banner.rs`), with the way back to the artist. The cover is large and
//! stays beside the tracks while they scroll, and under it one picture of
//! your years with it. At the left are the tracks, by disc when there is more
//! than one, with the other versions of the record under them. Then the cover
//! goes up with them, and the rest has the whole width, each part under a
//! rule: one quiet row of the artist's other records, and who made the album
//! (`credits.rs`).
//!
//! What it reads: `albums.get` and `history.album`, and the artist's records
//! for the row at the foot, read through a view that is closed at once, and
//! `albums.credits` apart from them. When the library changes it is read
//! again; after a change of plays alone, only the album and your history with
//! it, and after a change of matches or credits alone, only the credits.
//!
//! GPUI has no blur for an image, so the banner's and the wash's are made
//! from the 128-pixel cover (`blur.rs`); a record with no cover has its
//! soft colours blurred instead.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AppContext, Bounds, Context, Entity, EventEmitter, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Pixels, Render, RenderImage, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, canvas, div, linear_color_stop, linear_gradient, point,
    prelude::FluentBuilder, px, size,
};
use ritornel_contract::methods::{AlbumsGet, AlbumsList, HistoryAlbum};
use ritornel_contract::{
    AlbumGetParams, AlbumPage, AlbumRef, AlbumTile, AlbumVersion, ContextKind, Event,
    FILTER_VERSION, Filter, HistoryAlbumParams, HistoryOf, Id, LibraryChange, LibrarySubject,
    ListParams, PlayContext, PlaySource, Predicate, Quality, SortKey,
};
use ritornel_ui::{InteractiveExt as _, ScrollState, ScrollView};

use crate::banner::{self, Actions, Banner};
use crate::link::{CreditsChanged, Link, LinkEvent, is_of_credits};
use crate::net::{Net, NoArt};
use crate::player::{Doing, Player};
use crate::problem::Problem;
use crate::record::{self, Words};
use crate::separate::{self, Joined};
use crate::theme;
use crate::tracks::Tracks;
use crate::wall::{PLAYER_BAR, TITLE_BAR, TileRow, viewport_of};
use crate::words::{self, AlbumColumns, COLUMN_GAP, album_columns, pictured};

mod credits;
mod identify;

const MEASURE: f32 = 1400.;
const COVER_TOP: f32 = 30.;
/// Where the header ends in the window, once it is the compact strip.
const HEADER_FOOT: f32 = TITLE_BAR + banner::STRIP;
/// Between the cover and the picture of your years under it.
const YEARS_GAP: f32 = 30.;
/// How many of the artist's other records are read for the row at the foot.
const MORE: u64 = 40;
/// The row at the foot: its covers, and the least gap between them.
const MORE_CARD: f32 = 116.;
const MORE_GAP: f32 = 16.;

/// What the page asks of the window.
pub(crate) enum AlbumEvent {
    Release(ritornel_contract::RecordType),
    /// Open a record's page: another version, or one of the artist's, its
    /// cover lifted from here when it is shown.
    Open(Arc<TileRow>, Option<record::Lift>),
    /// Up to the record's artist.
    Artist(Id, SharedString),
    /// The record is no longer in the library (or no library is held).
    Gone,
}

/// Everything the page reads, at once.
struct Read {
    page: AlbumPage,
    history: Option<HistoryOf>,
    more: Option<Vec<AlbumTile>>,
}

/// One of the page's pictures. A reply belongs to the size and cover it was asked for.
#[derive(Default)]
struct PictureRead {
    asked: bool,
    request: u64,
    retries: crate::covers::Retries,
}

impl PictureRead {
    fn reset(&mut self) {
        self.asked = false;
        self.request += 1;
        self.retries = Default::default();
    }

    /// A read that failed is asked again at once, not after its wait. One
    /// that was read, or that the server has none of, stays as it is.
    fn retry_now(&mut self) {
        self.retries = Default::default();
    }

    fn ask(&mut self, art: Id, now: Instant) -> Option<u64> {
        if self.asked || self.retries.waits(art, now) {
            return None;
        }
        self.asked = true;
        self.request += 1;
        Some(self.request)
    }

    fn finish<T>(&mut self, art: Id, result: &Result<T, NoArt>, now: Instant) -> Option<Duration> {
        if matches!(result, Err(NoArt::Failed)) {
            self.asked = false;
            Some(self.retries.failed(art, now))
        } else {
            self.retries.read(art);
            None
        }
    }
}

pub(crate) struct Album {
    net: Arc<Net>,
    player: Entity<Player>,
    album: AlbumRef,
    tracks: Entity<Tracks>,
    track_bounds: Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    /// A song search found, still to be brought into view.
    bring: bool,
    /// The thing whose menu is open, or closing, as the page began to draw.
    menued: Option<(String, f32)>,
    pub row: Arc<TileRow>,
    /// Where the row at the foot has its covers, for them to travel from and back to.
    pub landings: Rc<record::Landings>,
    page: Option<AlbumPage>,
    history: Option<HistoryOf>,
    more: Vec<AlbumTile>,
    credits: credits::Credits,
    identify: Option<identify::Sheet>,
    more_covers: crate::covers::ImageCache,
    portraits: crate::covers::ImageCache,
    fetches: crate::covers::FetchBag,
    revision: u64,
    /// Whether it is behind another page, and what it missed there.
    freshness: crate::stage::Freshness,
    /// Until the records at the foot arrive, a plays-only read is insufficient.
    whole_wanted: bool,
    reading: Option<Task<()>>,
    problem: Option<Problem>,
    /// Whether the server reported this record no longer exists.
    gone: bool,
    /// The wall's cover, drawn until the large one comes.
    pub small: Option<Arc<RenderImage>>,
    large: Option<(Arc<RenderImage>, Instant)>,
    /// The scale at which the large cover was requested.
    pictured_scale: f32,
    /// Each picture retries separately and ignores replies for old artwork or scales.
    large_read: PictureRead,
    blur_read: PictureRead,
    /// The cover blurred for the wash, and for the banner.
    pub blur: crate::blur::Shown,
    banner_blur: crate::blur::Shown,
    pub(crate) scroll: Entity<ScrollState>,
    /// How far the page has scrolled when the cover starts to go up with it,
    /// by the last layout. None while nothing follows the tracks: it stays.
    leaves: Rc<Cell<Option<f32>>>,
    /// Whether the cover is somewhere else for now: travelling.
    pub cover_away: bool,
    /// How it shows while it arrives or leaves, as the stage moves it.
    pub look: crate::moves::Look,
    _subs: [Subscription; 3],
}

impl EventEmitter<AlbumEvent> for Album {}

impl Album {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        net: Arc<Net>,
        link: &Entity<Link>,
        player: Entity<Player>,
        album: AlbumRef,
        row: Arc<TileRow>,
        small: Option<Arc<RenderImage>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // When the library changes, what the page shows is read again: through
        // a new session when the server is found again, and when a
        // satellite's hub is back.
        let followed = cx.subscribe(link, |page: &mut Self, _, event: &LinkEvent, cx| {
            if page.gone {
                return;
            }
            let plays_only = match event {
                LinkEvent::Connected(net) => {
                    page.reset_revision_line(cx);
                    page.net = Arc::clone(net);
                    page.reset_picture_reads();
                    page.more_covers.reset_session();
                    page.portraits.reset_session();
                    false
                }
                // The same session, its hub back: what could not be read
                // while it was away is read again, and revisions restart in
                // case the hub was restored from a lower backup.
                LinkEvent::Restated(net) => {
                    let back = crate::away::back(&page.net, net);
                    page.net = Arc::clone(net);
                    if !back {
                        return;
                    }
                    page.reset_revision_line(cx);
                    // Retry failed covers and any portraits the hub could
                    // not supply. Keep the pictures already on the page.
                    page.large_read.retry_now();
                    page.blur_read.retry_now();
                    page.more_covers.reset_retries();
                    page.portraits.reset_session();
                    false
                }
                LinkEvent::Server(Event::Library(event)) => {
                    let artwork = crate::covers::have_changed(event);
                    if artwork {
                        page.portraits.retry_missing();
                    }
                    let credits = event.changed.iter().any(is_of_credits)
                        || artwork && page.credits.expects_portraits();
                    let newer = event.library_revision > page.revision;
                    let plays_only = !event.changed.is_empty()
                        && event
                            .changed
                            .iter()
                            .all(|of| *of == LibraryChange::Stats || is_of_credits(of));
                    // A read of the whole page reads the credits too. A
                    // service's state moves no revision, so there is none to
                    // compare for them.
                    if credits && (plays_only || !newer) {
                        page.read_credits(cx);
                    }
                    if !newer {
                        return;
                    }
                    if artwork {
                        page.retry_missing_pictures();
                    }
                    plays_only
                }
                _ => return,
            };
            if let Some(plays_only) = page.freshness.heard(plays_only) {
                page.read(plays_only, cx);
            }
        });
        let credited = cx.subscribe(link, |page: &mut Self, _, _: &CreditsChanged, cx| {
            if !page.gone {
                page.portraits.retry_missing();
                page.read_credits(cx);
            }
        });
        let scroll = cx.new(|_| ScrollState::new());
        let scrolled = cx.observe(&scroll, |_, _, cx| cx.notify());
        let mut page = Self {
            net,
            player: player.clone(),
            album,
            tracks: cx.new(|cx| Tracks::new(player.clone(), cx)),
            track_bounds: Rc::default(),
            bring: false,
            menued: None,
            row,
            landings: Rc::default(),
            page: None,
            history: None,
            more: Vec::new(),
            credits: Default::default(),
            identify: None,
            more_covers: crate::covers::ImageCache::default(),
            portraits: crate::covers::ImageCache::prune_over(0).reject_unkept(),
            fetches: crate::covers::FetchBag::default(),
            revision: 0,
            freshness: crate::stage::Freshness::default(),
            whole_wanted: false,
            reading: None,
            problem: None,
            gone: false,
            small,
            large: None,
            pictured_scale: 0.,
            large_read: Default::default(),
            blur_read: Default::default(),
            blur: None,
            banner_blur: None,
            scroll,
            leaves: Rc::default(),
            cover_away: false,
            look: crate::moves::Look::default(),
            _subs: [followed, credited, scrolled],
        };
        cx.on_release(|page, cx| {
            page.release_images(cx);
        })
        .detach();
        page.read(false, cx);
        page.pictures(window, cx);
        page
    }

    fn reset_revision_line(&mut self, cx: &mut gpui::App) {
        self.reading = None;
        self.freshness.clear_missed();
        self.credits.reconnected();
        self.drop_identify(cx);
        self.revision = 0;
    }

    fn reset_picture_reads(&mut self) {
        self.large_read.reset();
        self.blur_read.reset();
    }

    /// Has the pictures that the server had none of asked for again.
    fn retry_missing_pictures(&mut self) {
        self.more_covers.retry_missing();
        if self.row.art.is_some() && self.large.is_none() {
            self.reset_picture_reads();
        }
    }

    /// Drops every picture this page owns from the sprite atlas. `small` is
    /// left alone because it belongs to the wall or a shared soft-colour cache.
    fn release_images(&mut self, cx: &mut gpui::App) {
        self.drop_images(false, cx);
    }

    /// Releases cached pictures when this page sits deep in back history,
    /// resetting picture read state so they reload if the user navigates back.
    pub(crate) fn trim_behind(&mut self, cx: &mut Context<Self>) {
        self.fetches.clear();
        self.tracks.update(cx, |tracks, _| {
            tracks.art = None;
        });
        self.drop_images(true, cx);
        self.small = None;
        self.pictured_scale = 0.;
        self.reset_picture_reads();
    }

    fn drop_images(&mut self, reset_more: bool, cx: &mut gpui::App) {
        let dropped = self.release_cover(cx);
        let drained = if reset_more {
            self.more_covers.reset(None, cx)
        } else {
            self.more_covers.drain(None, cx)
        };
        // A trimmed page keeps its credits, including the set of portrait IDs.
        let portraits = self.portraits.drain(None, cx);
        self.portraits.reset_session();
        if dropped && !drained && !portraits {
            crate::platform::give_back();
        }
    }

    fn release_cover(&mut self, cx: &mut gpui::App) -> bool {
        let images = [
            self.large.take().map(|pair| pair.0),
            self.blur.take().map(|pair| pair.0),
            self.banner_blur.take().map(|pair| pair.0),
        ];
        let mut dropped = false;
        for image in images.into_iter().flatten() {
            crate::covers::drop_unshared(image, None, cx);
            dropped = true;
        }
        dropped
    }

    /// What the hub is told is on screen while this page is.
    pub(crate) fn subject(&self) -> LibrarySubject {
        match self.album {
            AlbumRef::ReleaseGroup { id } => LibrarySubject::Album { id },
            AlbumRef::Release { id } => LibrarySubject::Release { id },
        }
    }

    /// Whether the server reported this record no longer exists.
    pub(crate) fn is_gone(&self) -> bool {
        self.gone
    }

    /// The page shown again, or put behind another: what changed while it
    /// was behind is read.
    pub(crate) fn seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        if !seen {
            self.scroll.update(cx, |scroll, _| scroll.settle());
        }
        if self.gone {
            return;
        }
        if let Some(plays_only) = self.freshness.shown(seen) {
            self.read(plays_only, cx);
        }
        self.credits_seen(seen, cx);
    }

    /// Reads the page, or after a change of plays alone only the album and
    /// your history with it, keeping the row at the foot and the credits as
    /// they were.
    fn read(&mut self, plays_only: bool, cx: &mut Context<Self>) {
        if self.reading.is_some() {
            self.freshness.defer(plays_only);
            return;
        }
        if !plays_only {
            self.read_credits(cx);
        }
        let plays_only = plays_only && !self.whole_wanted;
        self.whole_wanted = !plays_only;
        if let Some(problem) = &mut self.problem {
            problem.retrying = true;
            cx.notify();
        }
        let client = Arc::clone(&self.net.client);
        let album = self.album;
        let read = self.net.rt().spawn(async move {
            let params = AlbumGetParams { album };
            let of = HistoryAlbumParams {
                album: Some(album),
                ..HistoryAlbumParams::default()
            };
            let (page, history) = tokio::join!(
                client.call::<AlbumsGet>(&params),
                client.call::<HistoryAlbum>(&of),
            );
            let page = page?;
            let more = if plays_only {
                None
            } else if let Some(artist) = page
                .tile
                .artist_credit
                .as_ref()
                .and_then(|credit| credit.artist_ids.first().copied())
            {
                let page_albums = client
                    .call::<AlbumsList>(&ListParams {
                        filter: Some(Filter {
                            version: FILTER_VERSION,
                            predicate: Predicate::ByArtist { artist_id: artist },
                        }),
                        sort: Some(SortKey::Discography),
                        offset: 0,
                        limit: Some(MORE + 1),
                        ..ListParams::default()
                    })
                    .await;
                match page_albums {
                    Ok(list) => {
                        let mine = [Id::from(page.release_group_id), Id::from(page.release_id)];
                        Some(
                            list.items
                                .into_iter()
                                .filter(|tile| !mine.contains(&tile.album.id()))
                                .take(MORE as usize)
                                .collect(),
                        )
                    }
                    Err(_) => None,
                }
            } else {
                Some(Vec::new())
            };
            Ok::<_, ritornel_client::Error>(Read {
                page,
                history: history.ok(),
                more,
            })
        });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            this.update(cx, |page, cx| {
                page.reading = None;
                match answer {
                    Ok(Ok(read)) => {
                        // The records at the foot are what a whole read adds:
                        // until they come, one is still wanted.
                        if read.more.is_some() {
                            page.whole_wanted = false;
                        }
                        page.took(read, cx);
                    }
                    Ok(Err(error)) if crate::net::not_found(&error) => page.vanished(cx),
                    Ok(Err(error)) => page.unreadable(error.to_string()),
                    Err(error) => page.unreadable(error.to_string()),
                }
                if !page.gone
                    && let Some(plays_only) = page.freshness.pending()
                {
                    page.read(plays_only, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// The record is no longer in the library: drop stale data and tell the
    /// shell so it can fall back cleanly.
    fn vanished(&mut self, cx: &mut Context<Self>) {
        self.gone = true;
        self.page = None;
        self.history = None;
        self.more.clear();
        self.credits = Default::default();
        self.problem = None;
        self.whole_wanted = false;
        self.fetches.clear();
        self.release_images(cx);
        self.tracks.update(cx, |tracks, cx| tracks.clear(cx));
        cx.emit(AlbumEvent::Gone);
    }

    /// A read failed. A page already read stays as it was.
    fn unreadable(&mut self, detail: String) {
        if self.page.is_none() {
            let now = crate::away::now_ms();
            self.problem = Some(Problem::after(self.problem.as_ref(), detail, now));
        }
    }

    fn took(&mut self, read: Read, cx: &mut Context<Self>) {
        let read_rev = read
            .history
            .as_ref()
            .map_or(read.page.library_revision, |history| {
                read.page.library_revision.min(history.library_revision)
            });
        self.revision = self.revision.max(read_rev);
        if let Some(history) = read.history {
            self.history = Some(history);
        }
        if let Some(more) = read.more {
            self.more = more;
        }
        let credit = read
            .page
            .tile
            .artist_credit
            .as_ref()
            .map(|credit| credit.text.clone());
        let context = PlayContext::of(ContextKind::Album, Some(read.page.release_id.into()));
        let songs = read.page.tracks.clone();
        self.tracks.update(cx, |tracks, cx| {
            tracks.set(songs, read.page.library_revision, credit, context, cx)
        });
        if self.row.art != read.page.tile.image_id.map(Into::into) {
            self.reset_picture_reads();
            self.release_cover(cx);
            self.small = None;
            // A new cover still travels back to the tile that opened this copy.
            let mut row = TileRow::of_album(read.page.tile.clone());
            if self.row.shown_release_id.is_some() {
                row.subject = self.row.subject;
                row.id = self.row.id;
                row.shown_release_id = self.row.shown_release_id;
            }
            self.row = Arc::new(row);
        }
        self.page = Some(read.page);
        self.arrange_credits(cx);
        self.problem = None;
    }

    /// The covers of the row at the foot, for only the columns that fit.
    fn more_pictures(&mut self, columns: usize, scale: f32, cx: &mut Context<Self>) {
        let px = (MORE_CARD * scale).ceil() as u32;
        self.more_covers.set_sizes(&[px]);
        let net = Arc::clone(&self.net);
        let arts: Vec<Id> = self
            .more
            .iter()
            .take(columns)
            .filter_map(|tile| tile.image_id.map(Id::from))
            .collect();
        for art in arts {
            self.more_covers
                .fetch(&net, art, px, cx, |page| &mut page.more_covers);
        }
    }

    /// Keep the previous cover until the new one is ready at this scale.
    fn read_cover(&mut self, art: Id, px: u32, cx: &mut Context<Self>) {
        let Some(request) = self.large_read.ask(art, Instant::now()) else {
            return;
        };
        let http = Arc::clone(&self.net.art);
        let sizes = self.net.image_sizes.clone();
        let read = self
            .net
            .rt()
            .spawn(async move { crate::covers::fetch_square(&http, &sizes, art, px).await });
        self.fetches.push(read.abort_handle());
        cx.spawn(async move |this, cx| {
            let image = read
                .await
                .unwrap_or(Err(NoArt::Failed))
                .map(|(image, _, _)| Arc::new(image));
            this.update(cx, |page, cx| {
                let state = &mut page.large_read;
                if state.request != request {
                    return;
                }
                if let Some(wait) = state.finish(art, &image, Instant::now()) {
                    crate::covers::notify_after(wait, cx);
                }
                if let Ok(image) = image {
                    let at = page.large.as_ref().map_or_else(Instant::now, |l| l.1);
                    if let Some((old, _)) = page.large.replace((image, at)) {
                        crate::covers::drop_unshared(old, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The large cover and the blurs for the
    /// banner and the wash; for a record with no cover, its soft colours.
    fn pictures(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scale = window.scale_factor();
        let scale_changed = self.pictured_scale != scale;
        self.pictured_scale = scale;
        let (width, viewport) = viewport_of(window);
        let radii = crate::blur::page_radii(width, viewport);
        let Some(art) = self.row.art else {
            if self.blur.is_none() {
                self.soft_pictures(radii, Some(window), cx);
            }
            return;
        };
        if scale_changed {
            self.large_read.reset();
        }
        let room = width - crate::upnext::rail(cx);
        // A short window can grow without another request at this display scale.
        let side = album_columns(content_width(room)).cover as f32;
        self.read_cover(art, (side * scale).ceil() as u32, cx);
        let Some(request) = self.blur_read.ask(art, Instant::now()) else {
            return;
        };
        let http = Arc::clone(&self.net.art);
        let dark = theme::dark();
        let blurs = self
            .net
            .rt()
            .spawn(async move { crate::blur::fetch_page(&http, art, radii, dark).await });
        self.fetches.push(blurs.abort_handle());
        cx.spawn(async move |this, cx| {
            let blurs = blurs.await.unwrap_or(Err(NoArt::Failed));
            this.update(cx, |page, cx| {
                if page.blur_read.request != request {
                    return;
                }
                if let Some(wait) = page.blur_read.finish(art, &blurs, Instant::now()) {
                    crate::covers::notify_after(wait, cx);
                }
                match blurs {
                    Ok(images) => {
                        crate::blur::replace_page(
                            &mut page.banner_blur,
                            &mut page.blur,
                            images,
                            None,
                            cx,
                        );
                    }
                    // A cover the server cannot make (one in a format it
                    // does not read) is no cover: the page takes the soft
                    // colours of a record with none, rather than no colour.
                    Err(_) => {
                        if page.blur.is_none() {
                            page.soft_pictures(radii, None, cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// What a record with no cover takes its soft colours from.
    fn soft_name(&self) -> String {
        self.row
            .no_cover
            .clone()
            .unwrap_or_else(|| format!("{}{}", self.row.title, self.row.artist))
    }

    /// For a record with no cover, the soft colours made from its title and
    /// artist supply the banner and page wash.
    fn soft_pictures(
        &mut self,
        radii: (usize, usize),
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let images = crate::blur::soft_page(&self.soft_name(), radii, theme::dark());
        crate::blur::replace_page(&mut self.banner_blur, &mut self.blur, images, window, cx);
    }

    /// A click on the `n`th record of the row at the foot, as a script asks.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn open_record(&mut self, n: usize, cx: &mut Context<Self>) {
        let Some(tile) = self.more.get(n) else { return };
        let row = Arc::new(TileRow::of_album(tile.clone()));
        let image = tile
            .image_id
            .and_then(|art| self.more_covers.get_any(art.into()));
        let lift = record::Lift::of(&self.landings, row.id, image);
        cx.emit(AlbumEvent::Open(row, lift));
    }

    /// Marks the song search found, to be brought to the middle of the page
    /// once it is drawn, when it is not in sight already.
    pub(crate) fn mark(&mut self, song: Id, cx: &mut Context<Self>) {
        self.bring = true;
        self.tracks.update(cx, |tracks, _| tracks.mark = Some(song));
    }

    /// Why its songs play: as this album.
    fn context(&self) -> Option<PlayContext> {
        let page = self.page.as_ref()?;
        Some(PlayContext::of(
            ContextKind::Album,
            Some(page.release_id.into()),
        ))
    }

    /// Every action uses the version on screen, in the order shown.
    pub(crate) fn play_all(&mut self, doing: Doing, cx: &mut Context<Self>) {
        let Some(page) = &self.page else { return };
        if page.tracks.is_empty() {
            return;
        }
        let source = PlaySource::Tracks {
            track_ids: page.tracks.iter().map(|t| t.track_id).collect(),
        };
        let name = page.tile.title.as_deref().unwrap_or(&self.row.title);
        let context = self.context();
        self.player
            .update(cx, |player, cx| {
                player.play_or_queue(source, context, name, doing, cx)
            })
            .detach();
    }

    /// Plays from the track at `at`, and the rest of the list follows.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn play_from(&mut self, at: usize, cx: &mut Context<Self>) {
        self.tracks
            .update(cx, |tracks, cx| tracks.play_from(at, cx));
    }

    /// The + of a track: it plays next, and says so for a moment.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn play_next(&mut self, at: usize, cx: &mut Context<Self>) {
        self.tracks
            .update(cx, |tracks, cx| tracks.play_next(at, cx));
    }

    /// A click on star `star` of the track at `at`.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn rate(&mut self, at: usize, star: u32, cx: &mut Context<Self>) {
        self.tracks
            .update(cx, |tracks, cx| tracks.rate(at, star, cx));
    }

    /// Up to the record's artist.
    pub(crate) fn up_to_artist(&mut self, cx: &mut Context<Self>) {
        let credit = self
            .page
            .as_ref()
            .and_then(|page| page.tile.artist_credit.as_ref());
        if let Some(credit) = credit
            && let Some(artist) = credit.artist_ids.first()
        {
            cx.emit(AlbumEvent::Artist(
                (*artist).into(),
                credit.text.clone().into(),
            ));
        }
    }

    /// Whether it is ready to be seen: what it shows read, and its picture
    /// there (`stage.ready`), or known not to be readable.
    pub(crate) fn ready(&self) -> bool {
        (self.page.is_some()
            && (self.row.art.is_none() || self.small.is_some() || self.blur.is_some()))
            || self.problem.is_some()
    }

    /// What its colour is borrowed from: the same again changes nothing.
    pub(crate) fn wash_key(&self) -> String {
        match self.row.art {
            Some(art) => format!("art:{art}"),
            None => format!("record:{}", self.row.id),
        }
    }

    /// Where the large cover is in the page area, for the cover to travel
    /// to, with the page laid out `width` points across: the window's
    /// width, less Up next's rail when the card moves the page over.
    pub(crate) fn cover_bounds(&self, width: f32, height: f32, cx: &gpui::App) -> Bounds<Pixels> {
        let layout = Layout::new(width, height - TITLE_BAR - PLAYER_BAR);
        layout.bounds(self.scroll.read(cx).shown(), self.leaves.get())
    }

    pub(crate) fn tracks_under_notice(&self, height: f32) -> bool {
        let bottom = px(height - crate::upnext::BOTTOM);
        self.track_bounds
            .get()
            .is_some_and(|bounds| bounds.top() < bottom && bounds.bottom() > bottom - px(40.))
    }

    /// The best cover there is now, for the journey back.
    pub(crate) fn best_cover(&self) -> Option<Arc<RenderImage>> {
        self.large
            .as_ref()
            .map(|(image, _)| Arc::clone(image))
            .or_else(|| self.small.clone())
    }

    /// The cover's images as drawn, the large coming up over the small.
    fn cover_images(&self) -> (Vec<(Arc<RenderImage>, f32)>, bool) {
        let mut images = Vec::new();
        let mut animating = false;
        if let Some(name) = &self.row.no_cover {
            images.push((theme::soft_cached(name), 1.));
            return (images, false);
        }
        if let Some(small) = &self.small {
            images.push((Arc::clone(small), 1.));
        }
        if let Some((large, at)) = &self.large {
            let shown = picture_opacity(*at);
            animating |= shown < 1.;
            images.push((Arc::clone(large), shown));
        }
        (images, animating)
    }

    /// What a release says that was put together of discs filed apart.
    fn set(&self, page: &AlbumPage, cx: &gpui::App) -> Option<gpui::Div> {
        let title = page.tile.title.as_deref().unwrap_or_default();
        let joined = Joined::Discs(page.release_id);
        (!page.discs.is_empty()).then(|| {
            quiet_line()
                .child(words::joined_from(page.discs.len()))
                .children(separate::button("split", title, joined, &self.net, cx))
        })
    }

    /// The other versions: one quiet line under the tracks, each a page of its own.
    fn versions(&self, page: &AlbumPage, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let versions: Vec<&AlbumVersion> = page
            .versions
            .iter()
            .filter(|version| version.release_id != page.release_id)
            .collect();
        if versions.is_empty() {
            return None;
        }
        let title = page.tile.title.clone().unwrap_or_default();
        let own = format(page.tile.quality.as_ref());
        // Saying a format tells something only when they differ.
        let differ = versions
            .iter()
            .any(|version| format(version.quality.as_ref()) != own);
        let mut line = quiet_line().child(format!(
            "{} in your library:\u{a0}",
            if versions.len() == 1 {
                "Another version"
            } else {
                "Other versions"
            }
        ));
        for (at, version) in versions.iter().enumerate() {
            let joined = Joined::Copies([page.release_id, version.release_id]);
            let name = version_name(version, &title, differ);
            let tile = AlbumTile {
                play_count: None,
                album: AlbumRef::Release {
                    id: version.release_id,
                },
                shown_release_id: Some(version.release_id),
                title: version.title.clone(),
                artist_credit: page.tile.artist_credit.clone(),
                year: version.year,
                track_count: version.track_count,
                duration_ms: 0,
                version_count: 0,
                image_id: page.tile.image_id,
                quality: version.quality.clone(),
            };
            let row = Arc::new(TileRow::of_album(tile));
            let link = ritornel_ui::reveal_focus(
                div()
                    .id(("version", at))
                    .rounded(px(4.))
                    .keyboard_button(name.clone(), theme::focus_ring())
                    .text_color(theme::ink())
                    .font_weight(FontWeight(550.))
                    .hover(|style| style.underline())
                    .active(theme::pressed)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(AlbumEvent::Open(Arc::clone(&row), None));
                    }))
                    .child(name.clone()),
            );
            let id = ("keep-separate", at);
            let apart = separate::button(id, &name, joined, &self.net, cx);
            // They wrap together, so the button stays beside its version.
            let version = div().flex().items_center();
            let version = version.children((at > 0).then(dot)).child(link);
            line = line.child(version.children(apart));
        }
        Some(line)
    }

    /// The artist's other records: one row, smaller and quieter than
    /// anything above it; its heading is the way to all of them.
    fn more(
        &self,
        page: &AlbumPage,
        content: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if self.more.is_empty() {
            return None;
        }
        let artist = page
            .tile
            .artist_credit
            .as_ref()
            .map_or_else(String::new, |credit| credit.text.clone());
        // As many as fit, the room left over spread evenly between them.
        let columns = more_columns(content);
        let gap = if columns > 1 {
            (content - columns as f32 * MORE_CARD) / (columns - 1) as f32
        } else {
            MORE_GAP
        };
        let mut row = div().flex().gap(px(gap));
        for (at, tile) in self.more.iter().take(columns).enumerate() {
            let title = tile.title.clone().unwrap_or_else(|| "Untitled".to_owned());
            let name = format!(
                "{title}{}",
                tile.artist_credit
                    .as_ref()
                    .map_or("", |credit| credit.text.as_str())
            );
            let opened = Arc::new(TileRow::of_album(tile.clone()));
            let picture = match tile.image_id {
                Some(art) => self.more_covers.get_any(art.into()),
                None => Some(theme::soft_cached(&name)),
            };
            let landings = Rc::clone(&self.landings);
            let lifted = picture.clone();
            let cover_of_record = picture.clone();
            let card = record::card(
                ("more", at),
                record::Card {
                    title: title.into(),
                    sub: tile.year.map(|year| year.to_string()).unwrap_or_default(),
                    picture,
                    side: MORE_CARD,
                    words: Words {
                        title: 13.,
                        sub: 12.5,
                        weight: 550.,
                    },
                    landing: Some((Rc::clone(&self.landings), opened.id)),
                    menu: crate::menu::strength(
                        self.menued.as_ref(),
                        &crate::menu::record_key(tile.album),
                    ),
                },
                window,
            )
            .on_click(cx.listener(move |_, _, _, cx| {
                let lift = record::Lift::of(&landings, opened.id, lifted.clone());
                cx.emit(AlbumEvent::Open(Arc::clone(&opened), lift));
            }));
            let card = crate::carry::record(card, tile, cover_of_record);
            row = row.child(ritornel_ui::reveal_focus(crate::menu::on_record(
                card, tile,
            )));
        }
        Some(
            div()
                .debug_selector(|| "album-more".into())
                .mt(px(64.))
                .pt(px(26.))
                .border_t_1()
                .border_color(theme::line())
                .child(ritornel_ui::reveal_focus(
                    div()
                        .id("more-by")
                        .rounded(px(6.))
                        .keyboard_button(format!("More by {artist}"), theme::focus_ring())
                        .mb(px(14.))
                        .flex()
                        .items_baseline()
                        .gap(px(10.))
                        .text_size(px(15.))
                        .font_weight(theme::text::WEIGHT_DEMI)
                        .text_color(theme::dim())
                        .hover(theme::hovered_ink)
                        .active(theme::pressed)
                        .on_click(cx.listener(|page, _, _, cx| page.up_to_artist(cx)))
                        .child(format!("More by {artist}"))
                        .child(div().text_color(theme::faint()).child("›")),
                ))
                .child(row),
        )
    }
}

/// A line under the tracks, quieter than they are.
fn quiet_line() -> gpui::Div {
    div()
        .mt(px(18.))
        .pl(px(14.))
        .flex()
        .flex_wrap()
        .items_center()
        .text_size(px(13.))
        .line_height(gpui::relative(1.6))
        .text_color(theme::dim())
}

fn dot() -> gpui::Div {
    div().text_color(theme::faint()).child("\u{a0}·\u{a0}")
}

/// Draws `child`, `width` across, where `at` says from the corner of what this
/// covers, or not at all if it says nowhere. It is asked once the page under it
/// is laid out, in the same frame.
fn placed(
    child: impl IntoElement,
    width: f32,
    at: impl FnOnce() -> Option<gpui::Point<Pixels>> + 'static,
) -> gpui::Canvas<Option<gpui::AnyElement>> {
    let mut child = child.into_any_element();
    canvas(
        move |area, window, cx| {
            let room = size(px(width).into(), gpui::AvailableSpace::MinContent);
            child.prepaint_as_root(area.origin + at()?, room, window, cx);
            Some(child)
        },
        |_, child, window, cx| {
            if let Some(mut child) = child {
                child.paint(window, cx);
            }
        },
    )
    .absolute()
    .size_full()
}

/// One layout for the page and the shared picture transition.
#[derive(Clone, Copy)]
struct Layout {
    gutter: f32,
    content: f32,
    beside: bool,
    side: f32,
    chart: f32,
}

impl Layout {
    fn new(width: f32, viewport: f32) -> Self {
        let AlbumColumns { beside, cover } = album_columns(content_width(width));
        // Leave room for the chart and its labels even in a short window.
        // Reserve it before the history arrives so the cover never jumps.
        let side = if beside {
            (cover as f32).min((viewport - 224.).floor().max(1.))
        } else {
            cover as f32
        };
        let gutter = gutter(width).max(((width - side - COLUMN_GAP - 900.) / 2.).round());
        let content = width - 2. * gutter;
        let chart = if beside {
            (viewport - side - 152.).clamp(64., 132.)
        } else {
            132.
        };
        Self {
            gutter,
            content,
            beside,
            side,
            chart,
        }
    }

    fn tracks_width(&self) -> f32 {
        if self.beside {
            self.content - self.side - COLUMN_GAP
        } else {
            self.content
        }
    }

    /// The first caption fits in the gap over the years. Each extra line
    /// moves the chart and the point where the whole column starts to scroll.
    fn under(&self, years: bool, captions: usize) -> f32 {
        let line = crate::artwork::credit::HEIGHT;
        if years {
            100. + self.chart + captions.saturating_sub(1) as f32 * line
        } else {
            captions as f32 * line
        }
    }

    /// How tall the part beside the cover is at the least, for what follows it
    /// to start under the cover as well.
    fn least(&self, under: f32) -> f32 {
        (COVER_TOP + self.side + under - banner::HEIGHT).max(0.)
    }

    /// How far the page has scrolled when the end of a part beside the cover,
    /// this tall, comes to the end of the cover's column.
    fn leaves(&self, part: f32, under: f32) -> f32 {
        (banner::HEIGHT + part - COVER_TOP - self.side - under).max(0.)
    }

    /// Where the cover is with the page scrolled this far: it stays in place
    /// until it leaves, and from there goes up as the page does.
    fn bounds(&self, top: f32, leaves: Option<f32>) -> Bounds<Pixels> {
        let (x, y) = if self.beside {
            let gone = leaves.map_or(0., |leaves| (top - leaves).max(0.));
            (self.gutter + self.content - self.side, COVER_TOP - gone)
        } else {
            (self.gutter, banner::HEIGHT + banner::BELOW - top)
        };
        Bounds::new(
            point(px(x), px(TITLE_BAR + y)),
            size(px(self.side), px(self.side)),
        )
    }

    /// How long the line under the header is, with the cover there. It is as
    /// wide as the tracks while the cover is beside them, and comes across the
    /// gap between the two as the cover goes up. Once the cover is past the
    /// line it has the whole width: the rest of it was behind the cover.
    fn line(&self, cover: Bounds<Pixels>) -> f32 {
        let pinned = TITLE_BAR + COVER_TOP;
        let gone = (pinned - f32::from(cover.top())) / (pinned + self.side - HEADER_FOOT);
        if !self.beside {
            self.content
        } else if gone < 1. {
            self.tracks_width() + gone.max(0.) * COLUMN_GAP
        } else {
            self.content
        }
    }
}

fn gutter(width: f32) -> f32 {
    ((width - MEASURE) / 2.).round().max(40.)
}

fn content_width(width: f32) -> f32 {
    width - 2. * gutter(width)
}

/// How many cards fit across the row at the foot for `content` points.
fn more_columns(content: f32) -> usize {
    (((content + MORE_GAP) / (MORE_CARD + MORE_GAP)).floor() as usize).max(1)
}

/// A format, said briefly: "FLAC 24/96", "MP3 320".
fn format(quality: Option<&Quality>) -> Option<String> {
    let best = &quality?.best;
    let codec = best.codec.to_uppercase();
    Some(if best.lossless {
        let rate = best.sample_rate_hz as f32 / 1000.;
        let rate = if rate.fract() == 0. {
            format!("{rate}")
        } else {
            format!("{rate:.1}")
        };
        match best.bit_depth {
            Some(depth) => format!("{codec} {depth}/{rate}"),
            None => codec,
        }
    } else {
        match best.bitrate_kbps {
            Some(rate) => format!("{codec} {rate}"),
            None => codec,
        }
    })
}

/// How a version is named beside this one: what sets it apart from the
/// record's title, its year, and its format when the formats differ.
fn version_name(version: &AlbumVersion, title: &str, differ: bool) -> String {
    let own = version
        .title
        .clone()
        .unwrap_or_else(|| "Untitled".to_owned());
    let apart = own
        .strip_prefix(&format!("{title} ("))
        .and_then(|rest| rest.strip_suffix(')'))
        .map_or_else(|| own.clone(), str::to_owned);
    let mut parts = vec![apart];
    if let Some(year) = version.year {
        parts.push(year.to_string());
    }
    if differ && let Some(format) = format(version.quality.as_ref()) {
        parts.push(format);
    }
    parts.join(", ")
}

/// The cover and credit portraits ease in over the picture already there.
fn picture_opacity(start: Instant) -> f32 {
    let ms = crate::moves::since(start, crate::moves::now());
    let t = crate::moves::progress(ms, theme::motion::MEDIUM_MS);
    1. - (1. - t).powi(3)
}

impl Render for Album {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (width, viewport) = viewport_of(window);
        // With Up next moving the page over, the page keeps to the room left
        // of the card; the banner still runs to the window's edge.
        let rail = crate::upnext::rail(cx);
        let layout = Layout::new(width - rail, viewport);
        let Layout {
            gutter,
            content,
            beside,
            side,
            chart,
        } = layout;
        let tracks_width = layout.tracks_width();
        let right = width - gutter - tracks_width;
        self.pictures(window, cx);
        self.menued = crate::menu::marked(window, cx);
        let bring_dy = if self.bring
            && let Some(row) = self.tracks.read(cx).marked.get()
        {
            self.bring = false;
            // Where the row is in the page's area, which starts under the title bar.
            let y = f32::from(row.origin.y) - crate::wall::TITLE_BAR;
            let height = f32::from(row.size.height);
            (y + height > viewport - 24.).then_some(y + height / 2. - viewport / 2.)
        } else {
            None
        };
        let frame = self.scroll.update(cx, |scroll, cx| {
            let moving = self.credits.advance(scroll, cx.background_executor().now());
            let mut frame = scroll.frame(viewport, window, cx);
            frame.animating |= moving;
            if let Some(dy) = bring_dy {
                scroll.shift(dy);
                frame.top = scroll.top();
                frame.shown = scroll.shown();
            }
            frame
        });
        let mut animating = frame.animating;
        let top = frame.shown;

        // The cover is a single menu target, including the part beside the header.
        let (images, coming) = self.cover_images();
        animating |= coming;
        let mut cover_box = div()
            .debug_selector(|| "album-cover".into())
            .relative()
            .size(px(side))
            .flex_none()
            .rounded(px(theme::radius::CARD))
            .bg(linear_gradient(
                180.,
                linear_color_stop(self.row.soft.0, 0.),
                linear_color_stop(self.row.soft.1, 1.),
            ))
            .shadow(theme::elevation::cover())
            .when(self.cover_away, |cover| cover.invisible())
            .when(!self.cover_away, |cover| {
                cover.children(crate::frost::piece(crate::frost::ground(self.row.soft), 1.))
            });
        // The record's menu, on its own cover, which wears the ring while it is open.
        let ringed =
            crate::menu::strength(self.menued.as_ref(), &format!("cover:{}", self.album.id()));
        if let Some(page) = &self.page {
            let release = page.release_id;
            let (album, title, credit) = (
                self.album,
                page.tile
                    .title
                    .clone()
                    .unwrap_or_else(|| "Untitled".to_owned()),
                page.tile.artist_credit.clone(),
            );
            cover_box =
                cover_box.on_mouse_down(gpui::MouseButton::Right, move |event, window, cx| {
                    cx.stop_propagation();
                    let entries =
                        crate::menu::cover_entries(album, release, &title, credit.as_ref(), cx);
                    crate::menu::popup(
                        format!("cover:{}", album.id()),
                        entries,
                        event.position,
                        window,
                        cx,
                    );
                });
        }
        for (image, opacity) in images.iter().filter(|_| !self.cover_away) {
            cover_box = cover_box.children(crate::frost::piece(
                crate::frost::Fill::Picture(Arc::clone(image)),
                *opacity,
            ));
        }
        for (image, opacity) in &images {
            cover_box = cover_box.child(theme::art_image(Arc::clone(image), side, 12., *opacity));
        }
        if ringed > 0. {
            cover_box = cover_box.child(crate::menu::ring(side, 12., ringed));
        }

        let choice = self
            .page
            .as_ref()
            .filter(|_| crate::artwork::can_choose(&self.net))
            .map(|page| ritornel_contract::ArtworkSubject::AlbumCover {
                album: AlbumRef::Release {
                    id: page.release_id,
                },
            });
        if let Some(subject) = choice.filter(|_| !self.cover_away) {
            let group = "album-picture";
            let button = crate::artwork::chooser_button(subject, group);
            let inset = theme::space::LG;
            let control = div()
                .w(px(side))
                .pr(px(inset))
                .flex()
                .justify_end()
                .child(button);
            let y = side - inset - theme::control::COMPACT;
            let leaves = self.leaves.clone();
            cover_box = cover_box.group(group).child(placed(control, side, move || {
                // A fixed control outside the scroll view cannot reveal itself on Tab.
                let top = layout.bounds(top, leaves.get()).top() - px(TITLE_BAR);
                (!beside || top + px(y) >= px(0.)).then_some(point(px(0.), px(y)))
            }));
        }

        let mut body = div()
            .pl(px(gutter))
            .pr(px(width - gutter - content))
            .w(px(width))
            .flex()
            .flex_col();
        let page = self.page.clone();
        let years = page.as_ref().and_then(|page| {
            let kind = match page.record_type {
                Some(ritornel_contract::RecordType::Single) => "single",
                Some(ritornel_contract::RecordType::Ep) => "EP",
                _ => "album",
            };
            pictured(self.history.as_ref()).map(|(history, span)| {
                record::years(
                    format!("You and this {kind}"),
                    &history.years,
                    span,
                    page.dominant_color,
                    chart,
                    window,
                )
            })
        });
        let source = page.as_ref().and_then(|p| p.cover_source.as_ref());
        let credit = source.and_then(crate::artwork::credit::cover);
        let edition = source.filter(|s| s.edition_unsure).map(|_| {
            let label = "Possibly another edition";
            let status = div()
                .id("cover-edition")
                .debug_selector(|| "cover-edition".into())
                .when_some(choice, |line, subject| {
                    line.cursor_pointer()
                        .keyboard_button(
                            "Possibly another edition · Choose Cover",
                            theme::focus_ring(),
                        )
                        .hover(|s| s.underline().text_color(theme::ink()))
                        .active(theme::pressed)
                        .on_click(move |_, window, cx| crate::artwork::choose(subject, window, cx))
                })
                .child(label);
            crate::artwork::credit::caption().child(ritornel_ui::reveal_focus(status))
        });
        let captions: Vec<_> = credit.into_iter().chain(edition).collect();
        // Only the part of the page below the header can paint or answer input.
        // The cover alone lies over it.
        let mask = (banner::HEIGHT - top).max(banner::STRIP);
        // Where the cover is with this frame's own layout: `leaves` is set as the
        // tracks are laid out, which is before anything over the page is placed.
        let cover_at = {
            let leaves = Rc::clone(&self.leaves);
            move || layout.bounds(top, leaves.get())
        };
        let under = layout.under(years.is_some(), captions.len());
        let mut fixed = None;
        if beside {
            let cover = cover_at.clone();
            let cover = placed(cover_box, side, move || {
                let at = cover().origin;
                Some(point(at.x, at.y - px(TITLE_BAR)))
            });
            // It goes under the header with the cover, whose foot `at` is given
            // from there.
            let below = |child: gpui::Div, gap: f32, height: Option<f32>| {
                let cover = cover_at.clone();
                div()
                    .absolute()
                    .inset_0()
                    .top(px(mask))
                    .overflow_hidden()
                    .child(placed(child, side, move || {
                        let foot = cover().bottom_left();
                        let y = foot.y - px(TITLE_BAR + mask) + px(gap);
                        height
                            .is_none_or(|h| y + px(h) > px(0.))
                            .then_some(point(foot.x, y))
                    }))
            };
            // Drop each link from the focus order as soon as its own line is hidden.
            let line = crate::artwork::credit::HEIGHT;
            let gap = YEARS_GAP + captions.len().saturating_sub(1) as f32 * line;
            let captions = captions
                .into_iter()
                .enumerate()
                .map(|(index, caption)| {
                    below(
                        div().flex().flex_col().child(caption),
                        index as f32 * line,
                        Some(line),
                    )
                })
                .collect::<Vec<_>>();
            let years = years.map(|years| {
                let years = div().debug_selector(|| "album-years".into()).child(years);
                below(years, gap, None).debug_selector(|| "album-years-area".into())
            });
            fixed = Some((captions, years, cover));
        } else {
            let cover_box = div()
                .w(px(side))
                .flex_none()
                .flex()
                .flex_col()
                .child(cover_box)
                .children(captions);
            body = body.child(
                div()
                    .mb(px(30.))
                    .flex()
                    .items_end()
                    .gap(px(32.))
                    .child(cover_box)
                    .children(years.map(|years| div().flex_1().min_w_0().child(years))),
            );
        }
        if let Some(page) = &page {
            // A song carried to Up next shows the record's cover, if it has one.
            let art = self
                .row
                .art
                .and(self.small.clone().or_else(|| self.best_cover()));
            self.tracks.update(cx, |tracks, _| {
                tracks.width = tracks_width.min(900.);
                tracks.columns = 1;
                tracks.art = art;
                tracks.disc_titles = page
                    .discs
                    .iter()
                    .filter_map(|disc| Some((disc.disc, disc.title.clone()?)))
                    .collect();
            });
            let tracks = self.tracks.clone();
            let versions = self.versions(page, cx);
            let set = self.set(page, cx);
            self.more_pictures(more_columns(content), window.scale_factor(), cx);
            let more = self.more(page, content, window, cx);
            let credits = self.credits_section(page, content, window, cx);
            let follows = more.is_some() || credits.is_some();
            let mut part = div()
                .debug_selector(|| "album-tracks".into())
                .relative()
                .w(px(tracks_width))
                .children(self.credits_preview(window, cx))
                .child(
                    div()
                        .relative()
                        .child(tracks)
                        .child(ritornel_ui::capture_bounds(self.track_bounds.clone())),
                )
                .children(set)
                .children(versions);
            if beside && follows {
                part = part.min_h(px(layout.least(under))).child({
                    let leaves = Rc::clone(&self.leaves);
                    canvas(
                        move |part, _, _| {
                            let part = f32::from(part.size.height);
                            leaves.set(Some(layout.leaves(part, under)));
                        },
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .size_full()
                });
            } else {
                self.leaves.set(None);
            }
            body = body.child(part).children(more).children(credits);
        } else {
            let notice = self.problem.as_ref().map(|problem| {
                problem.notice(
                    "This album could not be read.",
                    cx.listener(|page, _, _, cx| page.read(false, cx)),
                )
            });
            body = body.children(notice);
        }
        let page_content = div()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(banner::HEIGHT + if beside { 0. } else { banner::BELOW }))
                    .flex_none(),
            )
            .child(body)
            .child(div().h(px(48.)).flex_none());

        // The banner, over the page.
        let title: SharedString = page
            .as_ref()
            .and_then(|page| page.tile.title.clone())
            .map_or_else(|| self.row.title.clone(), Into::into);
        let up_label: SharedString = page
            .as_ref()
            .and_then(|page| page.tile.artist_credit.as_ref())
            .map_or_else(
                || self.row.artist.clone(),
                |credit| credit.text.clone().into(),
            );
        let banner = Banner {
            choose_pictures: false,
            title,
            year: page.as_ref().and_then(|p| p.tile.year),
            facts: page.as_ref().map(words::album_facts).unwrap_or_default(),
            release: page.as_ref().and_then(|p| p.record_type).map(|kind| {
                let label = words::release_type(kind);
                div()
                    .flex()
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("album-release")
                            .debug_selector(|| "album-release".into())
                            .keyboard_button(
                                format!("Filter by release type: {label}"),
                                theme::on_media::white(),
                            )
                            .hover(|s| s.text_color(theme::on_media::white()).underline())
                            .active(theme::pressed)
                            .child(label)
                            .on_click(
                                cx.listener(move |_, _, _, cx| cx.emit(AlbumEvent::Release(kind))),
                            ),
                    )
                    .child(" · ")
                    .into_any_element()
            }),
            up_label,
            playable: page.as_ref().is_some_and(|page| !page.tracks.is_empty()),
            backdrop: self.banner_blur.clone(),
            color: theme::deep(page.as_ref().and_then(|page| page.dominant_color)),
            artist: None,
            header: None,
            expects_portrait: false,
            portrait: None,
            picture: (1., 1.),
            // In the light the header is a band of its own, to both edges, and
            // needs none.
            line: theme::dark().then(|| {
                canvas(
                    |_, _, _| (),
                    move |at, (), window, _| {
                        let long = layout.line(cover_at());
                        let line = Bounds::new(at.origin, size(px(long), px(1.)));
                        window.paint_quad(gpui::fill(line, theme::on_media::line()));
                    },
                )
                .h(px(1.))
                .into_any_element()
            }),
        };
        let actions = Actions {
            up: Rc::new(|page: &mut Self, cx: &mut Context<Self>| page.up_to_artist(cx)),
            play: Rc::new(Self::play_all),
        };
        let (banner, coming) = banner.render(top, width, gutter, right, &actions, window, cx);
        animating |= coming;

        if animating {
            window.request_animation_frame();
        }
        let sheet = self.identify_overlay(window, cx);
        let body_opacity = self.look.body;
        ScrollView::new(
            "album",
            self.scroll.clone(),
            width,
            theme::scrollbar(),
            ritornel_ui::tab_group(1, page_content),
        )
        .wheel_reader(crate::elastic::wheel)
        .aria_label("Album")
        .top_inset(crate::banner::STRIP)
        .transition(self.look.hop, body_opacity)
        .scrollbar_inset(crate::upnext::scrollbar_inset(cx))
        .wrap_content(move |area| {
            let content = div()
                .absolute()
                .inset_0()
                .top(px(mask))
                .overflow_hidden()
                .child(div().absolute().inset_0().top(px(-mask)).child(area));
            crate::frost::faded(body_opacity, content).into_any_element()
        })
        .overlay(
            div()
                .absolute()
                .size_full()
                .opacity(self.look.banner)
                .child(crate::frost::faded(self.look.banner, banner))
                .children(fixed.map(|(credit, years, cover)| {
                    let column = div().absolute().inset_0();
                    let column = column.children(credit).children(years).child(cover);
                    crate::frost::faded(self.look.banner, column)
                }))
                .children(sheet),
        )
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    reason = "a JSON value's index answers null for what is not there"
)]
mod tests {
    use super::*;
    use crate::places::tests::{Answers, hub, until};

    fn tiny() -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]))
    }

    #[test]
    fn the_hubs_return_asks_again_only_for_a_picture_that_failed() {
        let art = Id::from_bytes([4; 16]);
        let now = Instant::now();
        let read = |result: Result<(), NoArt>| {
            let mut picture = PictureRead::default();
            assert!(picture.ask(art, now).is_some());
            picture.finish(art, &result, now);
            picture.retry_now();
            picture.ask(art, now).is_some()
        };
        assert!(read(Err(NoArt::Failed)));
        assert!(!read(Ok(())));
        assert!(!read(Err(NoArt::Missing)));
    }

    #[test]
    fn a_picture_failure_retries_and_a_new_cover_invalidates_old_replies() {
        let art = Id::from_bytes([1; 16]);
        let now = Instant::now();
        let mut read = PictureRead::default();
        let first = read.ask(art, now);
        assert!(first.is_some());
        assert!(read.ask(art, now).is_none());
        let Some(wait) = read.finish::<()>(art, &Err(NoArt::Failed), now) else {
            unreachable!()
        };
        assert!(read.ask(art, now).is_none());
        assert!(read.ask(art, now + wait).is_some());
        assert!(
            read.finish::<()>(art, &Err(NoArt::Missing), now + wait)
                .is_none()
        );
        assert!(read.ask(art, now + wait * 2).is_none());
        read.reset();
        assert_ne!(first, Some(read.request));
        assert!(read.ask(art, now).is_some());
    }

    #[test]
    fn a_cover_that_could_not_be_read_is_asked_for_again_after_a_wait_and_a_missing_one_never() {
        let mut more = crate::covers::ImageCache::default();
        let (failing, missing) = (Id::from_bytes([3; 16]), Id::from_bytes([4; 16]));
        let now = Instant::now();
        more.set_sizes(&[100]);
        let g_fail = more
            .want(failing, 100, now)
            .unwrap_or_else(|| unreachable!());
        let g_miss = more
            .want(missing, 100, now)
            .unwrap_or_else(|| unreachable!());
        // Drawn again at once, as a failure draws the page: neither is asked.
        let landed = more.land(failing, 100, g_fail, Err(NoArt::Failed), now);
        assert_eq!(landed.retry_after, Some(Duration::from_secs(2)));
        more.land(missing, 100, g_miss, Err(NoArt::Missing), now);
        assert!(more.want(failing, 100, now).is_none());
        assert!(more.want(missing, 100, now).is_none());
        // After the wait the one that failed is asked again; the missing
        // one is not.
        let later = now + Duration::from_secs(2);
        let g_fail = more
            .want(failing, 100, later)
            .unwrap_or_else(|| unreachable!());
        assert!(more.want(missing, 100, later).is_none());
        // A new session asks at once.
        assert!(
            more.land(failing, 100, g_fail, Err(NoArt::Failed), later)
                .retry_after
                .is_some()
        );
        more.reset_retries();
        let g_old = more
            .want(failing, 100, later)
            .unwrap_or_else(|| unreachable!());
        // A failure for a size the row has left asks nothing more, and a
        // read for it does not end the wait at the size it has now.
        more.set_sizes(&[200]);
        assert_eq!(
            more.land(failing, 100, g_old, Err(NoArt::Failed), later)
                .retry_after,
            None
        );
        let g_new = more
            .want(failing, 200, later)
            .unwrap_or_else(|| unreachable!());
        assert!(
            more.land(failing, 200, g_new, Err(NoArt::Failed), later)
                .retry_after
                .is_some()
        );
        assert!(
            !more
                .land(failing, 100, g_old, Ok((tiny(), 4)), later)
                .notify
        );
        assert!(more.want(failing, 200, later).is_none());
    }

    #[test]
    fn more_columns_matches_visible_row_width() {
        assert_eq!(more_columns(100.), 1);
        let columns = |width| more_columns(Layout::new(width, 772.).content);
        assert_eq!(columns(860.), 6);
        assert_eq!(columns(900.), 6);
        assert_eq!(columns(1400.), 10);
        assert_eq!(columns(3000.), 10);
    }

    pub(super) fn open_with_link(
        net: Net,
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<Album>, Entity<Link>, &mut gpui::VisualTestContext) {
        cx.executor().allow_parking();
        let id = Id::from_bytes([7; 16]);
        let link = cx.update(crate::link::unlinked);
        let row = TileRow {
            subject: crate::wall::Subject::Album(AlbumRef::ReleaseGroup { id: id.into() }),
            shown_release_id: None,
            id,
            title: "Invented Album".into(),
            artist: "Invented Artist".into(),
            names: (None, None),
            initial: Default::default(),
            round: false,
            art: None,
            soft: theme::soft("Invented Album"),
            no_cover: None,
            artist_id: None,
            plays: None,
            year: None,
        };
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |window, cx| {
            let player = cx.new(|cx| Player::unheard(&followed, cx));
            let album = AlbumRef::ReleaseGroup { id: id.into() };
            let row = Arc::new(row);
            Album::new(
                Arc::new(net),
                &followed,
                player,
                album,
                row,
                None,
                window,
                cx,
            )
        });
        (page, link, cx)
    }

    fn open(
        net: Net,
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<Album>, &mut gpui::VisualTestContext) {
        let (page, _, cx) = open_with_link(net, cx);
        (page, cx)
    }

    pub(super) fn album_json(rev: u64, title: &str) -> serde_json::Value {
        let id = Id::from_bytes([7; 16]);
        let group = ritornel_contract::ReleaseGroupId::from(id);
        serde_json::json!({
            "ref": AlbumRef::ReleaseGroup { id: group }, "title": title,
            "releaseId": ritornel_contract::ReleaseId::from(id), "releaseGroupId": group,
            "trackCount": 0, "durationMs": 0, "versionCount": 1,
            "shelf": "albums", "tracks": [], "versions": [],
            "libraryRevision": rev, "catalogRevision": rev
        })
    }

    pub(super) fn history_json(rev: u64, plays: u64) -> serde_json::Value {
        serde_json::json!({
            "plays": plays, "lastYear": 0, "years": [], "records": [], "sentence": [],
            "libraryRevision": rev,
        })
    }

    #[gpui::test]
    fn hub_restore_resets_revision_and_accepts_lower_change(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::LibraryEvent;

        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                ("albums.get".into(), Ok(album_json(50, "Before Restore"))),
                ("history.album".into(), Ok(history_json(50, 5))),
                ("albums.get".into(), Ok(album_json(10, "After Restore"))),
                ("history.album".into(), Ok(history_json(10, 1))),
                ("albums.get".into(), Ok(album_json(11, "After Change 11"))),
                ("history.album".into(), Ok(history_json(11, 2))),
                ("albums.get".into(), Ok(album_json(10, "Local Reconnect"))),
                ("history.album".into(), Ok(history_json(10, 1))),
                ("albums.get".into(), Ok(album_json(11, "Local Change 11"))),
                ("history.album".into(), Ok(history_json(11, 2))),
            ]);
        let (client, asked) = crate::places::tests::scripted(answers, None);
        let (page, link, cx) = open_with_link(Net::satellite(Arc::clone(&client), true), cx);
        until(cx, "loaded at revision 50", |cx| {
            page.read_with(cx, |page, _| page.revision == 50)
        });

        // Hub goes away, restores from 50 to 10, and comes back in the same local session.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Restated(Arc::new(Net::satellite(
                Arc::clone(&client),
                false,
            ))));
            cx.emit(LinkEvent::Restated(Arc::new(Net::satellite(
                Arc::clone(&client),
                true,
            ))));
        });
        until(cx, "re-read restored revision 10", |cx| {
            asked.of("albums.get").len() == 2
                && page.read_with(cx, |page, _| {
                    page.page.as_ref().and_then(|p| p.tile.title.as_deref())
                        == Some("After Restore")
                })
        });
        assert_eq!(
            page.read_with(cx, |page, _| page.revision),
            10,
            "hub return must reset revision line to restored revision 10"
        );

        // Next change at revision 11 must be accepted.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 11,
                catalog_revision: 11,
                changed: vec![LibraryChange::Metadata],
            })));
        });
        until(cx, "accepted revision 11 after restore", |cx| {
            asked.of("albums.get").len() == 3
                && page.read_with(cx, |page, _| {
                    page.revision == 11
                        && page.page.as_ref().and_then(|p| p.tile.title.as_deref())
                            == Some("After Change 11")
                })
        });

        // Local reconnect after restore also resets revisions and accepts 11.
        page.update(cx, |page, _| page.revision = 50);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Away);
            cx.emit(LinkEvent::Connected(Arc::new(Net::satellite(
                Arc::clone(&client),
                true,
            ))));
        });
        until(cx, "re-read revision 10 on local reconnect", |cx| {
            asked.of("albums.get").len() == 4
                && page.read_with(cx, |page, _| {
                    page.revision == 10
                        && page.page.as_ref().and_then(|p| p.tile.title.as_deref())
                            == Some("Local Reconnect")
                })
        });
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 11,
                catalog_revision: 11,
                changed: vec![LibraryChange::Stats],
            })));
        });
        until(cx, "accepted revision 11 after local reconnect", |cx| {
            asked.of("albums.get").len() == 5
                && page.read_with(cx, |page, _| {
                    page.revision == 11
                        && page.page.as_ref().and_then(|p| p.tile.title.as_deref())
                            == Some("Local Change 11")
                })
        });
    }

    /// What the page sends of `curation.apply` when its one control of this name is
    /// pressed.
    fn pressed(
        album: serde_json::Value,
        control: &'static str,
        cx: &mut gpui::TestAppContext,
    ) -> serde_json::Value {
        let answers = Answers::default();
        plan(&answers, "albums.get", album);
        let (net, asked) = hub(Vec::new(), answers);
        let (page, cx) = open(net, cx);
        until(cx, "album loaded", |cx| {
            page.read_with(cx, |page, _| page.ready())
        });
        cx.simulate_resize(size(px(1400.), px(850.)));
        assert!(cx.refresh().is_ok());
        let control = at(cx, control).center();
        cx.simulate_click(control, gpui::Modifiers::none());
        until(cx, "the answer", |_| !asked.of("curation.apply").is_empty());
        asked.of("curation.apply").remove(0)
    }

    #[gpui::test]
    fn version_is_kept_separate_by_one_press(cx: &mut gpui::TestAppContext) {
        let ids = [7, 8].map(|id| ritornel_contract::ReleaseId::from(Id::from_bytes([id; 16])));
        let mut album = album_json(1, "Blue Canvas");
        album["versions"] = serde_json::json!([{
            "releaseId": ids[1], "title": "Blue Canvas", "trackCount": 3, "shown": false,
        }]);
        let sent = pressed(album, "keep-separate-0", cx);
        assert_eq!(sent["type"], "keep_apart");
        assert_eq!(sent["releaseIds"], serde_json::json!(ids));
        assert!(sent.get("artistIds").is_none());
    }

    #[gpui::test]
    fn disc_set_is_split_by_one_press(cx: &mut gpui::TestAppContext) {
        let (mut album, _) = album_of(1, 2);
        album["tracks"][1]["disc"] = 2.into();
        album["discs"] = serde_json::json!([{"disc": 1}, {"disc": 2, "title": "Night Side"}]);
        let release = album["releaseId"].clone();
        let sent = pressed(album, "split", cx);
        assert_eq!(
            (&sent["type"], &sent["releaseId"]),
            (&"split".into(), &release)
        );
    }

    #[gpui::test]
    fn source_credit_opens_the_release(cx: &mut gpui::TestAppContext) {
        let url = "https://example.org/release/2";
        let mut album = album_json(1, "Blue Canvas");
        if let Some(page) = album.as_object_mut() {
            page.insert(
                "coverSource".into(),
                serde_json::json!({
                    "source": "discogs", "editionUnsure": false,
                    "credit": "Data provided by Discogs", "creditUrl": url
                }),
            );
        }
        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(("albums.get".into(), Ok(album)));
        let (net, _) = hub(Vec::new(), answers);
        let (page, cx) = open(net, cx);
        until(cx, "album loaded", |cx| {
            page.read_with(cx, |page, _| page.ready())
        });
        for width in [800., 1400.] {
            cx.simulate_resize(size(px(width), px(850.)));
            assert!(cx.refresh().is_ok());
            let line = cx.debug_bounds("cover-credit");
            assert!(line.is_some());
            cx.simulate_click(line.unwrap_or_default().center(), gpui::Modifiers::none());
            assert_eq!(cx.opened_url().as_deref(), Some(url));
        }
    }

    #[gpui::test]
    fn downloaded_cover_comes_onto_the_open_page(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::LibraryEvent;

        let art = Id::from_bytes([3; 16]);
        let mut covered = album_json(4, "Tin Weather");
        if let Some(page) = covered.as_object_mut() {
            let image = ritornel_contract::ImageId::from(art);
            page.insert("imageId".into(), serde_json::json!(image));
            let source = serde_json::json!({"source": "coverartarchive", "editionUnsure": true});
            page.insert("coverSource".into(), source);
        }
        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                ("albums.get".into(), Ok(album_json(3, "Tin Weather"))),
                ("history.album".into(), Ok(history_json(3, 1))),
                ("albums.get".into(), Ok(covered)),
                ("history.album".into(), Ok(history_json(4, 1))),
            ]);
        let (client, asked) = crate::places::tests::scripted(answers, None);
        let (page, link, cx) = open_with_link(Net::satellite(client, true), cx);
        until(cx, "read", |cx| {
            page.read_with(cx, |page, _| page.revision == 3)
        });
        assert_eq!(page.read_with(cx, |page, _| page.row.art), None);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 4,
                catalog_revision: 3,
                changed: vec![LibraryChange::Artwork],
            })));
        });
        until(cx, "show the cover", |cx| {
            page.read_with(cx, |page, _| page.row.art == Some(art))
        });
        assert_eq!(asked.of("albums.get").len(), 2);
    }

    #[gpui::test]
    fn late_read_after_hub_return_and_reconnect_while_behind_is_ignored(
        cx: &mut gpui::TestAppContext,
    ) {
        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                ("albums.get".into(), Ok(album_json(50, "Stale Pre-Restore"))),
                ("history.album".into(), Ok(history_json(50, 5))),
                ("albums.get".into(), Ok(album_json(10, "Fresh Restored"))),
                ("history.album".into(), Ok(history_json(10, 1))),
            ]);
        let gate = crate::places::tests::Gate::on("albums.get", 0);
        let (client, asked) = crate::places::tests::scripted(answers, Some(&gate));
        let (page, link, cx) = open_with_link(Net::satellite(Arc::clone(&client), true), cx);
        until(cx, "initial read started", |_| {
            asked.of("albums.get").len() == 1
        });

        // Put the page behind another while the rev-50 read is still in flight,
        // then drop and return the hub.
        page.update(cx, |page, cx| page.seen(false, cx));
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Restated(Arc::new(Net::satellite(
                Arc::clone(&client),
                false,
            ))));
            cx.emit(LinkEvent::Restated(Arc::new(Net::satellite(
                Arc::clone(&client),
                true,
            ))));
        });
        gate.release_and_flush(&client, cx);
        assert_eq!(
            page.read_with(cx, |page, _| page.revision),
            0,
            "late pre-restore read must not land after hub return"
        );

        // Returning to the page reads the restored revision 10.
        page.update(cx, |page, cx| page.seen(true, cx));
        until(cx, "read fresh restored album when shown", |cx| {
            page.read_with(cx, |page, _| {
                page.revision == 10
                    && page.page.as_ref().and_then(|p| p.tile.title.as_deref())
                        == Some("Fresh Restored")
            })
        });

        // Also cover a late old-session read on a local reconnect while behind.
        let old_answers = Answers::default();
        old_answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                ("albums.get".into(), Ok(album_json(60, "Stale Old Session"))),
                ("history.album".into(), Ok(history_json(60, 6))),
            ]);
        let reconnect_gate = crate::places::tests::Gate::on("albums.get", 0);
        let (old_client, old_asked) =
            crate::places::tests::scripted(old_answers, Some(&reconnect_gate));
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(Net::satellite(
                Arc::clone(&old_client),
                true,
            ))));
        });
        until(cx, "old session read started", |_| {
            old_asked.of("albums.get").len() == 1
        });
        page.update(cx, |page, cx| page.seen(false, cx));
        let fresh_answers = Answers::default();
        fresh_answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                ("albums.get".into(), Ok(album_json(10, "Fresh Session"))),
                ("history.album".into(), Ok(history_json(10, 1))),
            ]);
        let (fresh_client, _) = crate::places::tests::scripted(fresh_answers, None);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(Net::satellite(
                fresh_client,
                true,
            ))));
        });
        reconnect_gate.release_and_flush(&old_client, cx);
        assert_eq!(
            page.read_with(cx, |page, _| page.revision),
            0,
            "late old-session read must not land after local reconnect"
        );
    }

    #[gpui::test]
    fn away_during_first_read_reports_problem_instead_of_blank_page(cx: &mut gpui::TestAppContext) {
        let (send, mut calls) = tokio::sync::mpsc::channel::<String>(16);
        let (answer, receive) = tokio::sync::mpsc::channel::<String>(16);
        let _runtime = crate::net::rt().enter();
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let asked = crate::places::tests::Asked::default();
        let heard = asked.clone();
        let drop_conn = Arc::new(tokio::sync::Notify::new());
        let drop_task = Arc::clone(&drop_conn);
        crate::net::rt().spawn(async move {
            let _hold = answer;
            while let Some(text) = calls.recv().await {
                if let Ok(ritornel_contract::Frame::Request(req)) =
                    ritornel_contract::Frame::decode(&text)
                {
                    heard
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((req.method, serde_json::Value::Null));
                    if heard.of("albums.get").len() == 1 {
                        drop_task.notified().await;
                        return;
                    }
                }
            }
        });
        let (page, link, cx) = open_with_link(Net::satellite(client, true), cx);
        until(cx, "first read started", |_| {
            asked.of("albums.get").len() == 1
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        drop_conn.notify_one();
        until(cx, "first read failure recorded problem", |cx| {
            page.read_with(cx, |page, _| page.problem.is_some() && page.ready())
        });
    }

    #[gpui::test]
    fn change_between_page_and_history_snapshots_keeps_lower_revision(
        cx: &mut gpui::TestAppContext,
    ) {
        use ritornel_contract::LibraryEvent;

        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                ("albums.get".into(), Ok(album_json(10, "At 10"))),
                ("history.album".into(), Ok(history_json(11, 2))),
                ("albums.get".into(), Ok(album_json(12, "At 12"))),
                ("history.album".into(), Ok(history_json(11, 2))),
                ("albums.get".into(), Ok(album_json(12, "At 12 Both"))),
                ("history.album".into(), Ok(history_json(12, 3))),
            ]);
        let (client, asked) = crate::places::tests::scripted(answers, None);
        let (page, link, cx) = open_with_link(Net::satellite(client, true), cx);
        until(cx, "initial skewed read finished", |cx| {
            page.read_with(cx, |page, _| page.page.is_some())
        });
        assert_eq!(
            page.read_with(cx, |page, _| page.revision),
            10,
            "watermark must stay at oldest snapshot (10) across page (10) and history (11)"
        );

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 11,
                catalog_revision: 11,
                changed: vec![LibraryChange::Metadata],
            })));
        });
        until(
            cx,
            "refreshed for change 11 with reverse skew (page 12, history 11)",
            |cx| {
                asked.of("albums.get").len() == 2
                    && page.read_with(cx, |page, _| {
                        page.revision == 11
                            && page.page.as_ref().and_then(|p| p.tile.title.as_deref())
                                == Some("At 12")
                    })
            },
        );

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 12,
                catalog_revision: 12,
                changed: vec![LibraryChange::Stats],
            })));
        });
        until(cx, "refreshed for change 12 after reverse skew", |cx| {
            asked.of("albums.get").len() == 3
                && page.read_with(cx, |page, _| {
                    page.revision == 12 && page.history.as_ref().map(|h| h.plays) == Some(3)
                })
        });
    }

    #[test]
    fn the_fixed_column_fits_above_the_player_and_outside_the_tracks() {
        for width in [900., 1180., 1260., 1400., 3400.] {
            for viewport in [432., 617., 772.] {
                let layout = Layout::new(width, viewport);
                let cover = layout.bounds(0., None);
                assert_eq!(cover, layout.bounds(banner::SLIDE + 200., None));
                assert_eq!(cover.right(), px(width - layout.gutter));
                assert!(layout.tracks_width() >= 476.);
                // The chart has a 30 pt gap, a heading and a labelled axis.
                assert!(cover.bottom() + px(100. + layout.chart) < px(TITLE_BAR + viewport));
            }
        }
    }

    /// The page of an invented album of this many tracks, with years of plays,
    /// in a window of this size.
    fn laid_out(
        tracks: u8,
        others: usize,
        credited: bool,
        window: (f32, f32),
        cx: &mut gpui::TestAppContext,
    ) -> (
        Entity<Album>,
        Entity<Link>,
        Answers,
        &mut gpui::VisualTestContext,
    ) {
        use gpui::VisualContext as _;
        let answers = Answers::default();
        plan_album(&answers, 5, tracks);
        let tile = |n: usize| {
            let id = Id::from_bytes([n as u8 + 20; 16]);
            serde_json::json!({
                "ref": AlbumRef::ReleaseGroup { id: id.into() }, "title": format!("Other {n}"),
                "trackCount": 9, "durationMs": 0, "versionCount": 1, "year": 1987,
            })
        };
        let list = serde_json::json!({
            "items": (0..others).map(tile).collect::<Vec<_>>(), "total": others,
            "offset": 0, "libraryRevision": 5, "catalogRevision": 5,
        });
        let span = serde_json::json!([{ "first": 0, "last": tracks - 1 }]);
        let person = |n: usize| {
            let role = serde_json::json!({"text": "Guitar", "tracks": span, "implied": false});
            serde_json::json!({
                "name": format!("Player {n}"), "tracks": span, "roles": [role], "moreRoles": 0,
            })
        };
        let release = ritornel_contract::ReleaseId::from(Id::from_bytes([7; 16]));
        let sections = serde_json::json!([{
            "heading": "performers", "secondary": false,
            "entries": (0..12).map(person).collect::<Vec<_>>(),
        }]);
        let credits = serde_json::json!({
            "releaseId": release, "providers": [], "moreEntries": 0, "libraryRevision": 5,
            "identification": {
                "releaseId": release, "seen": "s", "outcome": "pending", "tied": [],
                "decidedAtMs": 1, "dormantChoices": [], "moreDormantChoices": 0,
                "refusals": [], "moreRefusals": 0,
            },
            "trackIds": (0..tracks).map(track_id).collect::<Vec<_>>(),
            "sections": if credited { sections } else { serde_json::json!([]) },
        });
        plan(&answers, "albums.list", list);
        plan(&answers, "albums.credits", credits);
        let (client, _) = crate::places::tests::scripted(Arc::clone(&answers), None);
        let net = Net::test_session(client, ritornel_contract::ServerRole::Hub);
        let (page, link, cx) = open_with_link(net, cx);
        cx.simulate_window_resize(cx.window_handle(), size(px(window.0), px(window.1)));
        until(cx, "read the page", |cx| {
            page.read_with(cx, |page, _| {
                page.page.is_some() && page.more.len() == others
            })
        });
        if credited {
            until(cx, "read the credits", |cx| {
                page.read_with(cx, |page, _| page.credits.is_shown())
            });
        }
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        (page, link, answers, cx)
    }

    fn plan(answers: &Answers, method: &str, answer: serde_json::Value) {
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back((method.into(), Ok(answer)));
    }

    fn track_id(n: u8) -> ritornel_contract::TrackId {
        Id::from_bytes([n + 100; 16]).into()
    }

    /// The next read of the album has this many tracks, and years of plays.
    fn plan_album(answers: &Answers, revision: u64, tracks: u8) {
        let (album, history) = album_of(revision, tracks);
        plan(answers, "albums.get", album);
        plan(answers, "history.album", history);
    }

    fn album_of(revision: u64, tracks: u8) -> (serde_json::Value, serde_json::Value) {
        let mut album = album_json(revision, "Invented Album");
        let row = |n: u8| {
            serde_json::json!({
                "trackId": track_id(n),
                "recordingId": ritornel_contract::RecordingId::from(Id::from_bytes([n + 50; 16])),
                "releaseId": album["releaseId"], "disc": 1, "track": n + 1, "title": "A Song",
                "playCount": 0, "copies": [], "loved": false,
            })
        };
        let rows: Vec<serde_json::Value> = (0..tracks).map(row).collect();
        album["tracks"] = rows.into();
        let artist = ritornel_contract::ArtistId::from(Id::from_bytes([9; 16]));
        album["artistCredit"] =
            serde_json::json!({"text": "Invented Artist", "artistIds": [artist]});
        let mut history = history_json(revision, 5);
        history["years"] = serde_json::json!([{"year": 2020, "plays": 5}]);
        history["span"] = serde_json::json!({"fromYear": 2018, "toYear": 2022});
        (album, history)
    }

    /// The page's own read of [`album_of`].
    fn read_of(revision: u64, tracks: u8) -> Read {
        let (album, history) = album_of(revision, tracks);
        let (album, history) = (
            serde_json::from_value(album),
            serde_json::from_value(history),
        );
        let (Ok(page), Ok(history)) = (album, history) else {
            unreachable!("an invented album")
        };
        Read {
            page,
            history: Some(history),
            more: None,
        }
    }

    /// Where a part of the page is drawn. The page has the window to itself in
    /// these tests, without the title bar over it.
    fn at(cx: &mut gpui::VisualTestContext, part: &'static str) -> Bounds<Pixels> {
        let bounds = cx.debug_bounds(part);
        assert!(bounds.is_some(), "{part} is not drawn");
        bounds.unwrap_or_default()
    }

    /// Scrolls by this much, and says how far the page has gone.
    fn scroll(page: &Entity<Album>, dy: f32, cx: &mut gpui::VisualTestContext) -> f32 {
        let state = page.read_with(cx, |page, _| page.scroll.clone());
        cx.update(|window, cx| {
            let viewport = viewport_of(window).1;
            state.update(cx, |state, cx| state.jump(dy, viewport, cx));
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| state.shown())
    }

    /// Goes down the whole page and up again, and looks at each step.
    fn go_through(
        page: &Entity<Album>,
        cx: &mut gpui::VisualTestContext,
        mut look: impl FnMut(f32, &mut gpui::VisualTestContext),
    ) {
        for step in [23., -31.] {
            let mut top = scroll(page, 0., cx);
            loop {
                look(top, cx);
                let next = scroll(page, step, cx);
                if (next - top).abs() < f32::EPSILON {
                    break;
                }
                top = next;
            }
        }
    }

    /// The line at the foot of the header, as it was painted.
    fn painted_line(cx: &mut gpui::VisualTestContext) -> Bounds<Pixels> {
        let foot = at(cx, "banner").bottom();
        let lines = cx.update(|window, _| {
            let scale = window.scale_factor();
            let quads = window.rendered_scene().quads.iter();
            let quads = quads.map(|quad| quad.bounds.map(|at| px(at.0 / scale)));
            let is_line = |at: &Bounds<Pixels>| at.size.height <= px(1.) && near(at.bottom(), foot);
            quads.filter(is_line).collect::<Vec<_>>()
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        lines[0]
    }

    /// The cover and the record cards that a window has painted, as much of each
    /// as is seen.
    fn painted(window: &Window) -> (Vec<Bounds<Pixels>>, Vec<Bounds<Pixels>>) {
        let (scale, width) = (
            window.scale_factor(),
            f32::from(window.viewport_size().width),
        );
        let side = Layout::new(width, viewport_of(window).1).side;
        let of_side = |side: f32| {
            let quads = window.rendered_scene().quads.iter();
            let quads = quads.filter(|quad| {
                let size = quad.bounds.size;
                (size.width.0 - side * scale).abs() < 1. && size.height == size.width
            });
            let seen = quads.map(|quad| quad.bounds.intersect(&quad.content_mask.bounds));
            seen.map(|at| at.map(|at| px(at.0 / scale))).collect()
        };
        (of_side(side), of_side(MORE_CARD))
    }

    /// Looks at the first frame after `change`, before anything that the change
    /// or the frame itself put off is done.
    fn first_frame_is_clear(
        cx: &mut gpui::VisualTestContext,
        change: impl FnOnce(&mut Window, &mut gpui::App),
    ) {
        cx.update(|window, cx| {
            change(window, cx);
            window.draw(cx).clear(cx);
            let (cover, cards) = painted(window);
            assert!(!cards.is_empty());
            let over = |at: &Bounds<Pixels>| cards.iter().any(|card| card.intersects(at));
            assert!(!cover.iter().any(over), "{cover:?} over {cards:?}");
        });
    }

    #[gpui::test]
    fn first_frame_of_a_wider_window_has_the_cover_in_its_place(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 12, true, (899., 760.), cx);
        scroll(&page, 1369., cx);
        first_frame_is_clear(cx, |window, cx| {
            window.resize(size(px(900.), px(760.)));
            window.bounds_changed(cx);
        });
        // It is there to be seen at the top.
        scroll(&page, -2000., cx);
        assert!(!cx.update(|window, _| painted(window).0).is_empty());
    }

    #[gpui::test]
    fn first_frame_of_a_shorter_list_has_the_cover_in_its_place(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 12, true, (1400., 760.), cx);
        scroll(&page, 900., cx);
        first_frame_is_clear(cx, |_, cx| {
            page.update(cx, |page, cx| {
                page.took(read_of(6, 16), cx);
                cx.notify();
            });
        });
    }

    fn near(a: Pixels, b: Pixels) -> bool {
        (f32::from(a) - f32::from(b)).abs() < 0.6
    }

    #[gpui::test]
    fn cover_stays_beside_the_tracks_and_leaves_with_them(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 3, true, (1400., 760.), cx);
        let pinned = px(COVER_TOP);
        let (mut stayed, mut left) = (0, 0);
        let mut last: Option<(f32, Pixels)> = None;
        go_through(&page, cx, |top, cx| {
            let (cover, tracks) = (at(cx, "album-cover"), at(cx, "album-tracks"));
            let years = at(cx, "album-years");
            assert!(near(years.top(), cover.bottom() + px(YEARS_GAP)));
            assert!(years.bottom() <= at(cx, "album-more").top(), "at {top}");
            if near(cover.top(), pinned) {
                stayed += 1;
            } else {
                // It went only once the tracks had come to its end.
                assert!(cover.top() < pinned && tracks.bottom() < pinned + px(620.));
                left += 1;
            }
            // It never goes further than the page does, or the other way.
            if let Some((before, y)) = last {
                let (scrolled, went) = (top - before, f32::from(y - cover.top()));
                let between = 0_f32.min(scrolled) - 0.6..=0_f32.max(scrolled) + 0.6;
                assert!(between.contains(&went), "{went} for {scrolled} at {top}");
            }
            last = Some((top, cover.top()));
        });
        assert!(stayed > 20 && left > 5, "{stayed} and {left}");
    }

    #[gpui::test]
    fn cover_goes_as_the_page_does_once_it_leaves(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 3, true, (1100., 760.), cx);
        let mut apart: Option<Pixels> = None;
        go_through(&page, cx, |top, cx| {
            let (cover, more) = (at(cx, "album-cover"), at(cx, "album-more"));
            if cover.top() < px(COVER_TOP - 1.) {
                let gap = more.top() - cover.top();
                assert!(near(gap, *apart.get_or_insert(gap)), "{gap:?} at {top}");
            }
        });
        assert!(apart.is_some());
    }

    /// Its words are the page's, and would not be read on the header.
    #[gpui::test]
    fn picture_of_your_years_goes_under_the_header(cx: &mut gpui::TestAppContext) {
        for tracks in [2, 30] {
            let (page, _, _, cx) = laid_out(tracks, 3, true, (1400., 760.), cx);
            go_through(&page, cx, |top, cx| {
                let header = px((banner::HEIGHT - top).max(banner::STRIP));
                assert_eq!(at(cx, "album-years-area").top(), header, "at {top}");
            });
        }
    }

    /// Has the page name where its cover is from, with a link.
    fn credit_cover(page: &Entity<Album>, cx: &mut gpui::VisualTestContext) {
        page.update(cx, |page, cx| {
            if let Some(page) = &mut page.page {
                page.cover_source = Some(ritornel_contract::CoverSource {
                    source: "discogs".into(),
                    edition_unsure: false,
                    credit: Some("Data provided by Discogs".into()),
                    credit_url: Some("https://example.org/release/2".into()),
                });
            }
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn cover_credit_goes_up_between_the_cover_and_the_years(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 3, true, (1400., 760.), cx);
        credit_cover(&page, cx);
        go_through(&page, cx, |top, cx| {
            let cover = at(cx, "album-cover");
            let Some(credit) = cx.debug_bounds("cover-credit") else {
                let header = px((banner::HEIGHT - top).max(banner::STRIP));
                let foot = cover.bottom() + px(crate::artwork::credit::HEIGHT);
                assert!(foot <= header, "{foot:?} at {top}");
                return;
            };
            assert!(near(credit.top(), cover.bottom() + px(4.)), "at {top}");
            assert_eq!(credit.left(), cover.left());
            assert!(credit.bottom() <= at(cx, "album-years").top(), "at {top}");
        });
    }

    #[gpui::test]
    fn uncertain_edition_clears_the_chart_and_scrolls_under_the_strip(
        cx: &mut gpui::TestAppContext,
    ) {
        let (page, _, _, cx) = laid_out(30, 3, true, (1100., 760.), cx);
        credit_cover(&page, cx);
        page.update(cx, |page, cx| {
            if let Some(source) = page.page.as_mut().and_then(|p| p.cover_source.as_mut()) {
                source.edition_unsure = true;
                source.credit_url = None;
            }
            cx.notify();
        });
        cx.run_until_parked();
        let status = at(cx, "cover-edition");
        assert!(status.top() >= at(cx, "cover-credit").bottom());
        assert!(status.bottom() <= at(cx, "album-years").top());
        scroll(&page, 5000., cx);
        assert!(cx.debug_bounds("cover-edition").is_none());
        assert!(cx.debug_bounds("cover-credit").is_none());
        scroll(&page, -5000., cx);
        page.update(cx, |page, cx| {
            if let Some(source) = page.page.as_mut().and_then(|p| p.cover_source.as_mut()) {
                source.credit = None;
            }
            cx.notify();
        });
        cx.run_until_parked();
        assert!(near(
            at(cx, "cover-edition").top(),
            at(cx, "album-cover").bottom() + px(4.)
        ));
    }

    #[gpui::test]
    fn what_follows_starts_under_a_credit_without_years(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(2, 3, true, (1400., 760.), cx);
        credit_cover(&page, cx);
        page.update(cx, |page, cx| {
            page.history = None;
            cx.notify();
        });
        cx.run_until_parked();
        go_through(&page, cx, |top, cx| {
            // The space over the row is as it is under any list.
            let foot = at(cx, "album-cover").bottom() + px(crate::artwork::credit::HEIGHT);
            let gap = at(cx, "album-more").top() - foot;
            assert!(near(gap, px(64.)), "{gap:?} at {top}");
        });
    }

    /// What Tab comes to in the frame that was last drawn.
    fn tab_stops(window: &mut Window, cx: &mut gpui::App) -> Vec<gpui::FocusHandle> {
        let mut seen = Vec::new();
        window.blur(cx);
        loop {
            window.focus_next(cx);
            match window.focused(cx) {
                Some(focus) if !seen.contains(&focus) => seen.push(focus),
                _ => break,
            }
        }
        window.blur(cx);
        seen
    }

    /// How many tab stops the credit adds to the first frame after `change`,
    /// next to the same page without one.
    fn credit_stops_at_first(
        page: &Entity<Album>,
        cx: &mut gpui::VisualTestContext,
        change: impl FnOnce(&mut Window, &mut gpui::App),
    ) -> usize {
        cx.update(|window, cx| {
            change(window, cx);
            window.draw(cx).clear(cx);
            let with = tab_stops(window, cx).len();
            page.update(cx, |page, cx| {
                let source = page.page.as_mut().and_then(|page| page.cover_source.take());
                assert!(source.is_some());
                cx.notify();
            });
            window.draw(cx).clear(cx);
            with - tab_stops(window, cx).len()
        })
    }

    #[gpui::test]
    fn cover_credit_out_of_sight_is_no_tab_stop(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 3, true, (1400., 760.), cx);
        for (dy, stops) in [(5000., 0), (-5000., 1)] {
            credit_cover(&page, cx);
            scroll(&page, dy, cx);
            assert_eq!(credit_stops_at_first(&page, cx, |_, _| {}), stops);
        }
    }

    #[gpui::test]
    fn first_frame_of_a_wider_window_has_no_stop_at_a_hidden_credit(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 12, true, (899., 760.), cx);
        credit_cover(&page, cx);
        scroll(&page, 1369., cx);
        let stops = credit_stops_at_first(&page, cx, |window, cx| {
            window.resize(size(px(900.), px(760.)));
            window.bounds_changed(cx);
        });
        assert_eq!(stops, 0);
    }

    #[gpui::test]
    fn first_frame_of_a_longer_list_has_a_stop_at_the_credit(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(6, 12, true, (1400., 760.), cx);
        credit_cover(&page, cx);
        scroll(&page, 5000., cx);
        let foot = at(cx, "album-cover").bottom() + px(crate::artwork::credit::HEIGHT);
        assert!(foot <= px(banner::STRIP));
        let stops = credit_stops_at_first(&page, cx, |_, cx| {
            page.update(cx, |page, cx| {
                let source = page
                    .page
                    .as_ref()
                    .and_then(|page| page.cover_source.clone());
                page.took(read_of(6, 30), cx);
                if let Some(page) = &mut page.page {
                    page.cover_source = source;
                }
                cx.notify();
            });
        });
        assert_eq!(stops, 1);
    }

    #[gpui::test]
    fn cover_credit_gone_out_of_sight_keeps_no_focus(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 3, true, (1400., 760.), cx);
        let others = cx.update(tab_stops);
        credit_cover(&page, cx);
        cx.update(|window, cx| {
            let stops = tab_stops(window, cx);
            let credit = stops.iter().find(|stop| !others.contains(stop));
            assert!(credit.is_some());
            credit.inspect(|credit| window.focus(credit, cx));
        });
        scroll(&page, 100., cx);
        assert!(cx.update(|window, cx| window.focused(cx)).is_some());
        scroll(&page, 5000., cx);
        assert_eq!(cx.update(|window, cx| window.focused(cx)), None);
        cx.simulate_keystrokes("enter");
        assert_eq!(cx.opened_url(), None);
    }

    /// Dark, the header has no edge but this line.
    #[gpui::test]
    fn line_under_the_header_follows_the_cover_out(cx: &mut gpui::TestAppContext) {
        assert!(theme::dark());
        for (window, tracks, content) in [(1100., 676., 1020.), (1400., 900., 1320.)] {
            let (page, _, _, cx) = laid_out(30, 3, true, (window, 760.), cx);
            let (mut before, mut during, mut after) = (0, 0, 0);
            let mut across = px(0.);
            go_through(&page, cx, |top, cx| {
                let (line, cover) = (painted_line(cx), at(cx, "album-cover"));
                assert_eq!(line.left(), px(40.));
                if cover.bottom() <= line.bottom() - px(1.) {
                    after += 1;
                    assert_eq!(line.size.width, px(content), "at {top}");
                } else if near(cover.top(), px(COVER_TOP)) {
                    before += 1;
                    assert!(near(line.size.width, px(tracks)), "at {top}");
                } else if cover.bottom() > line.bottom() + px(1.) {
                    // Its end is in the gap, and the cover hides what is to come.
                    during += 1;
                    across = across.max(line.size.width - px(tracks));
                    let gap = px(40. + tracks)..=cover.left();
                    assert!(gap.contains(&line.right()), "{line:?} {cover:?} at {top}");
                }
            });
            // It has come nearly all of the way by then.
            assert!(across > px(COLUMN_GAP * 0.8), "{across:?} at {window}");
            assert!(
                before > 5 && during > 5 && after > 5,
                "{before} {during} {after}"
            );
        }
    }

    #[gpui::test]
    fn wheel_moves_the_cover_with_the_page(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 3, true, (1400., 760.), cx);
        let leaves = page.read_with(cx, |page, _| page.leaves.get());
        assert!(leaves.is_some_and(|leaves| leaves > 0.));
        for (dy, steps) in [(-40., 60), (40., 60)] {
            for _ in 0..steps {
                cx.simulate_event(gpui::ScrollEvent {
                    position: point(px(200.), px(500.)),
                    delta: gpui::ScrollDelta::Pixels(point(px(0.), px(dy))),
                    ..Default::default()
                });
                cx.run_until_parked();
                let shown = page.read_with(cx, |page, cx| page.scroll.read(cx).shown());
                let gone = (shown - leaves.unwrap_or_default()).max(0.);
                assert!(near(at(cx, "album-cover").top(), px(COVER_TOP - gone)));
            }
        }
    }

    #[gpui::test]
    fn what_follows_a_short_list_starts_under_the_cover(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(2, 3, true, (1400., 760.), cx);
        let mut apart: Option<Pixels> = None;
        go_through(&page, cx, |top, cx| {
            let gap = at(cx, "album-more").top() - at(cx, "album-years").bottom();
            assert!(gap > px(0.), "at {top}");
            // There is no list for it to stay beside.
            assert!(near(gap, *apart.get_or_insert(gap)), "{gap:?} at {top}");
        });
    }

    #[gpui::test]
    fn what_follows_the_tracks_has_the_whole_width(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(12, 12, true, (1100., 760.), cx);
        for (window, content, tracks, across) in [(1100., 1020., 676., 3), (1400., 1320., 900., 4)]
        {
            use gpui::VisualContext as _;
            cx.simulate_window_resize(cx.window_handle(), size(px(window), px(760.)));
            scroll(&page, 0., cx);
            assert_eq!(at(cx, "album-tracks").size.width, px(tracks));
            for part in ["album-more", "credits"] {
                assert_eq!(at(cx, part).size.width, px(content), "{part} at {window}");
                assert_eq!(at(cx, part).left(), px(40.));
            }
            // The first row of the credits, and the one after it.
            let first = at(cx, "credit-0-0").top();
            let rows = ["credit-0-2", "credit-0-3", "credit-0-4"];
            let in_first = rows.map(|part| at(cx, part).top() == first);
            assert_eq!(in_first, [true, across > 3, false], "at {window}");
        }
    }

    #[gpui::test]
    fn cover_that_nothing_follows_stays(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 0, false, (1400., 760.), cx);
        go_through(&page, cx, |_, cx| {
            assert_eq!(at(cx, "album-cover").top(), px(COVER_TOP));
        });
        // Nor is there room kept under a short list, for a page that fits.
        let short = page.read_with(cx, |page, _| page.leaves.get());
        assert_eq!(short, None);
    }

    #[gpui::test]
    fn narrow_page_has_the_cover_above_the_tracks(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(12, 3, true, (860., 760.), cx);
        let cover = at(cx, "album-cover");
        assert_eq!(cover.bottom() + px(30.), at(cx, "album-tracks").top());
        assert_eq!(page.read_with(cx, |page, _| page.leaves.get()), None);
        for part in ["album-tracks", "album-more", "credits"] {
            assert_eq!(at(cx, part).size.width, px(780.), "{part}");
        }
        let journey = |page: &Album, cx: &gpui::App| page.cover_bounds(860., 760., cx);
        let before = page.read_with(cx, journey);
        assert_eq!(before.top() - px(TITLE_BAR), cover.top());
        let top = scroll(&page, 100., cx);
        assert_eq!(page.read_with(cx, journey).top(), before.top() - px(top));
    }

    /// The cover's journey to a wall or a record starts where it is drawn.
    #[gpui::test]
    fn journey_starts_where_the_cover_has_gone(cx: &mut gpui::TestAppContext) {
        let (page, _, _, cx) = laid_out(30, 3, true, (1400., 760.), cx);
        let cover = |page: &Album, cx: &gpui::App| page.cover_bounds(1400., 760., cx);
        for dy in [0., 900., 200., -150.] {
            scroll(&page, dy, cx);
            let (drawn, from) = (at(cx, "album-cover"), page.read_with(cx, cover));
            assert!(near(drawn.top(), from.top() - px(TITLE_BAR)));
            assert_eq!(drawn.left(), from.left());
        }
        // Another page over this one, and Back to it.
        let (top, drawn) = (scroll(&page, 0., cx), at(cx, "album-cover"));
        assert!(drawn.top() < px(0.));
        page.update(cx, |page, cx| page.seen(false, cx));
        page.update(cx, |page, cx| page.seen(true, cx));
        assert_eq!(scroll(&page, 0., cx), top);
        assert_eq!(at(cx, "album-cover"), drawn);
    }

    /// A read that has other tracks moves what follows them, with nobody there
    /// to scroll.
    #[gpui::test]
    fn cover_follows_a_list_that_has_changed(cx: &mut gpui::TestAppContext) {
        let (page, link, answers, cx) = laid_out(30, 3, true, (1400., 760.), cx);
        scroll(&page, 900., cx);
        let before = at(cx, "album-cover").top();
        plan_album(&answers, 6, 36);
        let event = ritornel_contract::LibraryEvent {
            library_revision: 6,
            catalog_revision: 6,
            changed: vec![LibraryChange::Stats],
        };
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(event)))
        });
        until(cx, "read the six tracks more", |cx| {
            page.read_with(cx, |page, _| page.revision == 6)
        });
        let after = at(cx, "album-cover").top();
        // Six rows of 40 points, less what brings it back to its place.
        assert!(near(after, (before + px(6. * 40.)).min(px(COVER_TOP))));
    }

    #[gpui::test]
    fn the_whole_cover_opens_the_record_menu(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, MouseButton, VisualContext as _};

        let id = Id::from_bytes([7; 16]);
        let group = ritornel_contract::ReleaseGroupId::from(id);
        let answer = serde_json::json!({
            "ref": AlbumRef::ReleaseGroup { id: group }, "title": "Invented Album",
            "releaseId": ritornel_contract::ReleaseId::from(id), "releaseGroupId": group,
            "trackCount": 0, "durationMs": 0, "versionCount": 1,
            "shelf": "albums", "tracks": [], "versions": [],
            "libraryRevision": 1, "catalogRevision": 1
        });
        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(("albums.get".into(), Ok(answer)));
        let (net, _) = hub(Vec::new(), answers);
        let (page, cx) = open(net, cx);
        cx.simulate_window_resize(cx.window_handle(), size(px(1260.), px(745.)));
        until(cx, "album loaded", |cx| {
            page.read_with(cx, |page, _| page.ready())
        });
        assert!(page.read_with(cx, |page, _| page.page.is_some()));
        assert!(cx.refresh().is_ok());
        // This window hosts the page directly, without the shell's title bar.
        for y in [80., 300.] {
            let at = point(px(1050.), px(y));
            cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::none());
            cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::none());
            cx.update(|_, cx| {
                assert!(
                    cx.has_global::<crate::menu::Marked>(),
                    "missed the cover at {y}"
                );
                cx.remove_global::<crate::menu::Marked>();
            });
        }
    }

    #[gpui::test]
    fn an_album_that_could_not_be_read_says_so_and_tries_again(cx: &mut gpui::TestAppContext) {
        // Every answer is a receipt, which is no album.
        let (net, asked) = hub(Vec::new(), Answers::default());
        let (page, cx) = open(net, cx);
        let failed = |page: &Album| {
            page.problem
                .as_ref()
                .is_some_and(|problem| !problem.retrying)
        };
        until(cx, "said it could not be read", |cx| {
            page.read_with(cx, |page, _| failed(page))
        });
        assert!(page.read_with(cx, |page, _| page.ready()));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let button = cx.debug_bounds("try-again");
        assert!(button.is_some() && cx.debug_bounds("notice").is_some());
        // It is in view where the songs would be, under the banner.
        let window = cx.update(|window, _| window.viewport_size());
        assert!(button.is_some_and(|button| button.bottom() < window.height));
        cx.simulate_click(button.unwrap_or_default().center(), gpui::Modifiers::none());
        until(cx, "read it again and failed", |cx| {
            asked.of("albums.get").len() == 2 && page.read_with(cx, |page, _| failed(page))
        });
        let during = page.update(cx, |page, cx| {
            page.read(false, cx);
            page.problem.as_ref().map(|problem| problem.retrying)
        });
        assert_eq!(during, Some(true));
    }
}

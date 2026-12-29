//! An artist's page: the banner from edge to edge made of their picture
//! (`banner.rs`), with their portrait standing clear at the right (or, with
//! none, the cover their picture is), and under it everything of theirs,
//! filed as a discography the way a person who knows the records would:
//! albums first, then singles, live recordings, collections and rarities,
//! the records they appear on, and last their songs that are on no record.
//! The server files them; the page lays them out. Each kind takes only the
//! room it needs, so a kind with two records sits beside the albums rather
//! than alone in a wide row.
//!
//! Your history with them (the years, and the records you played most)
//! stands in a column beside the records when there is room for it, and
//! stays as they scroll; otherwise it goes under them. With no plays of
//! theirs there is none.
//!
//! What it reads: `artists.get`, their records (`albums.list`) and their
//! songs on no record (`tracks.list`), and `history.artist`; again when the
//! library changes, and after a change of plays alone only their songs and
//! your history with them.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    AppContext, Context, ElementId, Entity, EventEmitter, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Render, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, canvas, div,
    prelude::FluentBuilder, px,
};
use ritornel_client::{Client, WholeList};
use ritornel_contract::methods::{AlbumsList, ArtistsGet, HistoryArtist, Method, TracksList};
use ritornel_contract::{
    AlbumTile, ArtistGetParams, ArtistPage, ContextKind, Event, FILTER_VERSION, Filter,
    HistoryArtistParams, HistoryOf, Id, LibraryChange, ListParams, Page, PlayContext, Predicate,
    RecordPlayed, Section, Shelf, SortKey, TrackRow,
};
use ritornel_ui::{InteractiveExt as _, ScrollState, ScrollView};

use crate::artwork::credit;
use crate::banner::{self, Actions, Banner};
use crate::link::{Link, LinkEvent};
use crate::net::{Net, NoArt};
use crate::player::{Doing, Many, Player};
use crate::problem::Problem;
use crate::record::{self, Words};
use crate::separate::{self, Joined};
use crate::theme;
use crate::tracks::Tracks;
use crate::wall::{TileRow, viewport_of};
use crate::words::artist::{
    CARD, FIRST_CARD, HISTORY_ACROSS, HISTORY_GAP, SHELF_GAP, artist_facts, has_history,
    history_beside, history_column, song_columns,
};
use crate::words::{pictured, plural};

/// The page's measure: it centres once the window is wider than this.
const MEASURE: f32 = 2000.;
/// The most rows one window of a list may hold: the server's limit.
const WINDOW: u64 = 500;
/// Where your history with them stays, under the banner's strip.
const STAYS_AT: f32 = 76.;
/// Between the parts of the page.
const PART_GAP: f32 = 44.;
/// Byte budget for shelf covers kept on one artist page.
const MAX_COVER_BYTES: usize = 16 * 1024 * 1024;
/// Logical cover sizes (points) fetched on an artist page.
const SMALL_COVER: f32 = 30.;
const SHELF_COVER: f32 = 140.;
const FEATURED_COVER: f32 = 220.;
const COVER_PTS: [f32; 3] = [SMALL_COVER, SHELF_COVER, FEATURED_COVER];

/// What the page asks of the window.
pub(crate) enum ArtistEvent {
    /// Open a record's page, its cover lifted from here when it is shown.
    Open(Arc<TileRow>, Option<record::Lift>),
    /// Up to all the artists, at this one.
    Up(Id),
    /// The artist is no longer in the library (or no library is held).
    Gone,
}

/// Reads a whole list page by page within a single `catalogRevision` snapshot.
async fn read_whole<M, T>(
    client: &Client,
    filter: Option<Filter>,
    sort: Option<SortKey>,
    with_sections: bool,
) -> Result<WholeList<T>, ritornel_client::Error>
where
    M: Method<Params = ListParams, Result = Page<T>>,
{
    client
        .read_all_pages::<M, T>(&ListParams {
            filter,
            sort,
            limit: Some(WINDOW),
            include_sections: with_sections.then_some(true),
            ..ListParams::default()
        })
        .await
}

fn filter(predicate: Predicate) -> Option<Filter> {
    Some(Filter {
        version: FILTER_VERSION,
        predicate,
    })
}

/// Whether a library event may change what the page lists: all but plays,
/// ratings and covers, so a change this app does not know among them.
fn catalog_changed(changed: &[LibraryChange]) -> bool {
    let catalog = |change: &LibraryChange| {
        use LibraryChange::{Artwork, Ratings, Stats};
        !matches!(change, Stats | Ratings | Artwork)
    };
    changed.is_empty() || changed.iter().any(catalog)
}

/// Records of one kind, under the heading they are shown with. `shelf` is
/// `None` for a shelf the server does not know either: one a newer server
/// filed records on.
#[derive(Debug, Clone, PartialEq)]
struct Shelved {
    shelf: Option<Shelf>,
    heading: SharedString,
    records: Vec<AlbumTile>,
}

/// Albums into shelves, by the sections that say where each begins. A
/// shelf this app knows is headed in its own words, and one it does not, or
/// that names none, in the server's, if it gives any.
fn shelve(albums: &[AlbumTile], sections: &[Section]) -> Vec<Shelved> {
    let mut shelves = Vec::new();
    for (at, section) in sections.iter().enumerate() {
        let start = section.index as usize;
        let end = sections
            .get(at + 1)
            .map_or(albums.len(), |next| next.index as usize);
        let records: Vec<AlbumTile> = albums
            .get(start..end.min(albums.len()))
            .unwrap_or_default()
            .to_vec();
        if records.is_empty() {
            continue;
        }
        let shelf = section.shelf.clone();
        let heading = match &shelf {
            Some(known) if known.is_known() => known.label(),
            _ if !section.label.trim().is_empty() => &section.label,
            _ => Shelf::Unrecognized(String::new()).label(),
        };
        shelves.push(Shelved {
            heading: heading.to_owned().into(),
            shelf,
            records,
        });
    }
    shelves
}

/// Everything the page reads, at once.
struct Read {
    artist: Option<ArtistPage>,
    shelves: Option<Vec<Shelved>>,
    songs: Vec<TrackRow>,
    songs_revision: Option<u64>,
    catalog_revision: Option<u64>,
    history: Option<HistoryOf>,
    revision: u64,
}

/// The page's pictures whose last read failed this time, as reads do
/// while a satellite's hub is away: not those the server has none of or
/// cannot make. They are kept for the picture the page shows, and let go
/// with it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Unread {
    portrait: bool,
    /// The banner's blur and the wash's, read together.
    blurs: bool,
}

/// One of the page's pictures, as `Unread` keeps them.
#[derive(Debug, Clone, Copy)]
enum Picture {
    Portrait,
    Blurs,
}

impl Unread {
    fn of(&mut self, picture: Picture) -> &mut bool {
        match picture {
            Picture::Portrait => &mut self.portrait,
            Picture::Blurs => &mut self.blurs,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PortraitBox {
    width: u32,
    height: u32,
    round: bool,
}

pub(crate) struct Artist {
    net: Arc<Net>,
    player: Entity<Player>,
    pub artist_id: Id,
    name: SharedString,
    /// Where its records have their covers, for them to travel from and back to.
    pub landings: Rc<record::Landings>,
    /// The thing whose menu is open, or closing, as the page began to draw.
    menued: Option<(String, f32)>,
    page: Option<ArtistPage>,
    shelves: Vec<Shelved>,
    tracks: Entity<Tracks>,
    history: Option<HistoryOf>,
    covers: crate::covers::ImageCache,
    /// The header keeps its full width, unlike square shelf covers.
    header: crate::covers::ImageCache,
    fetches: crate::covers::FetchBag,
    /// Generation bumped whenever in-flight fetches are aborted so late
    /// cancellation callbacks cannot mark cancelled work as failed.
    fetch_gen: u64,
    /// Which of the artist's header pictures have an active read in flight.
    in_flight_pictures: Unread,
    revision: u64,
    catalog_revision: u64,
    /// Whether it is behind another page, kept for Back, and what changed
    /// meanwhile.
    freshness: crate::stage::Freshness,
    /// Whether the read wanted is of the whole page: a read of plays alone
    /// does not stand in for it.
    whole_wanted: bool,
    reading: Option<Task<()>>,
    problem: Option<Problem>,
    /// Whether the server reported this artist no longer exists.
    gone: bool,
    /// Their portrait as it came, at its own shape.
    portrait: Option<Arc<image::RgbaImage>>,
    /// The portrait made for the banner's box (`banner::melted`): the box's
    /// size in device pixels, the picture, and when the first was shown.
    melted: Option<(PortraitBox, Arc<RenderImage>, Instant)>,
    /// Whether the portrait is away while a copy of it travels.
    pub portrait_away: bool,
    /// Whether the banner's picture could not be read: then there is none
    /// to wait for, or to land on.
    picture_failed: bool,
    missing_blur: bool,
    /// Whether a portrait is being made now: one at a time.
    melting: bool,
    /// The size its box has now, in device pixels: what is made next.
    wanted: Option<PortraitBox>,
    /// Their picture blurred for the wash, and for the banner.
    pub blur: crate::blur::Shown,
    banner_blur: crate::blur::Shown,
    /// The picture the page's pictures were made from, and whether it is
    /// their portrait: a portrait added or taken away can keep the picture's
    /// ID, when it is the same as a cover's.
    pictured_for: Option<(Option<Id>, bool)>,
    /// The scale at which the portrait was requested.
    pictured_scale: f32,
    /// The last read of the portrait and the blurs asked for: an earlier
    /// one coming late, for another display or picture, is let go.
    portrait_read: u64,
    blur_read: u64,
    /// The pictures that failed this time, and those to ask for again at
    /// the next draw, once each: once a session begins, or the hub is back.
    unread: Unread,
    read_unread: Unread,
    /// Counts the sessions begun and the hub's returns: a read begun before
    /// the last that fails after it is asked for again.
    returns: u64,
    /// Whether the blurs shown are another picture's, or
    /// none: then one that cannot be read gives soft colour in its place,
    /// and otherwise what is shown stays.
    stale_blurs: bool,
    /// How many reads of pictures are under way, for tests to wait on.
    #[cfg(test)]
    pictures_in_flight: usize,
    pub(crate) scroll: Entity<ScrollState>,
    /// The width card bounds were measured at, and the column of history and
    /// what it stands beside.
    measured_area: f32,
    column: Rc<Cell<f32>>,
    beside_height: Rc<Cell<f32>>,
    /// How it shows while it arrives or leaves, as the stage moves it.
    pub look: crate::moves::Look,
    _subs: [Subscription; 2],
}

/// How far the banner's blur and the wash's spread, for the window's size.
fn blur_radii(window: &Window) -> (usize, usize) {
    let (width, viewport) = viewport_of(window);
    crate::blur::page_radii(width, viewport)
}

impl EventEmitter<ArtistEvent> for Artist {}

impl Artist {
    pub(crate) fn new(
        net: Arc<Net>,
        link: &Entity<Link>,
        player: Entity<Player>,
        artist_id: Id,
        name: SharedString,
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
                    page.net = Arc::clone(net);
                    // Revisions are the server's: another may count from
                    // lower.
                    page.reset_revision_line();
                    // What could not be read is asked for again at once.
                    page.covers.reset_session();
                    page.header.reset_session();
                    page.returns += 1;
                    page.read_unread = page.unread;
                    false
                }
                // The same session, its hub back: what could not be read
                // while it was away is read again, once, and revisions restart
                // in case the hub was restored from a lower backup.
                LinkEvent::Restated(net) => {
                    let back = crate::away::back(&page.net, net);
                    page.net = Arc::clone(net);
                    if !back {
                        return;
                    }
                    page.reset_revision_line();
                    page.covers.reset_retries();
                    page.header.reset_retries();
                    page.returns += 1;
                    page.read_unread = page.unread;
                    false
                }
                LinkEvent::Server(Event::Library(event))
                    if {
                        let has_catalog = catalog_changed(&event.changed);
                        // An empty `changed` list is a wildcard change (matching
                        // `catalog_changed`), so check both watermarks.
                        let has_history_or_ratings = event.changed.is_empty()
                            || event.changed.iter().any(|change| {
                                matches!(change, LibraryChange::Stats | LibraryChange::Ratings)
                            });
                        // Nor does a cover raise the catalog's revision.
                        let has_newer =
                            has_history_or_ratings || crate::covers::have_changed(event);
                        (has_catalog && event.catalog_revision > page.catalog_revision)
                            || (has_newer && event.library_revision > page.revision)
                    } =>
                {
                    if crate::covers::have_changed(event) {
                        page.covers.retry_missing();
                        page.header.retry_missing();
                        // The portrait and its blurs bypass the cover cache.
                        // Supersede an outstanding 404 as well as a known one.
                        page.read_unread.portrait |=
                            page.picture_failed || page.in_flight_pictures.portrait;
                        page.read_unread.blurs |=
                            page.missing_blur || page.in_flight_pictures.blurs;
                    }
                    !event.changed.is_empty()
                        && event
                            .changed
                            .iter()
                            .all(|change| *change == LibraryChange::Stats)
                }
                _ => return,
            };
            if let Some(plays_only) = page.freshness.heard(plays_only) {
                page.read(plays_only, cx);
            }
        });
        let scroll = cx.new(|_| ScrollState::new());
        let scrolled = cx.observe(&scroll, |_, _, cx| cx.notify());
        let mut page = Self {
            net,
            player: player.clone(),
            artist_id,
            name,
            landings: Rc::default(),
            menued: None,
            page: None,
            shelves: Vec::new(),
            tracks: cx.new(|cx| Tracks::new(player, cx)),
            history: None,
            covers: crate::covers::ImageCache::by_bytes(MAX_COVER_BYTES, 1),
            header: crate::covers::ImageCache::scans(),
            fetches: crate::covers::FetchBag::default(),
            fetch_gen: 0,
            in_flight_pictures: Unread::default(),
            revision: 0,
            catalog_revision: 0,
            freshness: crate::stage::Freshness::default(),
            whole_wanted: false,
            reading: None,
            problem: None,
            gone: false,
            portrait: None,
            melted: None,
            melting: false,
            portrait_away: false,
            picture_failed: false,
            missing_blur: false,
            wanted: None,
            blur: None,
            banner_blur: None,
            pictured_for: None,
            pictured_scale: 0.,
            portrait_read: 0,
            blur_read: 0,
            unread: Unread::default(),
            read_unread: Unread::default(),
            returns: 0,
            stale_blurs: true,
            #[cfg(test)]
            pictures_in_flight: 0,
            scroll,
            measured_area: 0.,
            column: Rc::new(Cell::new(0.)),
            beside_height: Rc::new(Cell::new(0.)),
            look: crate::moves::Look::default(),
            _subs: [followed, scrolled],
        };
        cx.on_release(|page, cx| {
            page.release_images(cx);
        })
        .detach();
        page.read(false, cx);
        page
    }

    fn reset_revision_line(&mut self) {
        self.reading = None;
        self.freshness.clear_missed();
        self.revision = 0;
        self.catalog_revision = 0;
    }

    fn drop_images(&mut self, reset_covers: bool, cx: &mut gpui::App) {
        self.header.reset(None, cx);
        let drained = if reset_covers {
            self.covers.reset(None, cx)
        } else {
            self.covers.drain(None, cx)
        };
        let mut released = false;
        let images = [
            self.melted.take().map(|(_, image, _)| image),
            self.blur.take().map(|(image, _)| image),
            self.banner_blur.take().map(|(image, _)| image),
        ];
        for image in images.into_iter().flatten() {
            crate::covers::drop_unshared(image, None, cx);
            released = true;
        }
        if released && !drained {
            crate::platform::give_back();
        }
    }

    /// Drops every picture this page owns from the sprite atlas when the page
    /// is released.
    fn release_images(&mut self, cx: &mut gpui::App) {
        self.drop_images(false, cx);
    }

    /// Releases cached pictures when this page sits deep in back history,
    /// resetting picture state so they reload if the user navigates back.
    pub(crate) fn trim_behind(&mut self, cx: &mut Context<Self>) {
        self.fetch_gen = self.fetch_gen.wrapping_add(1);
        self.fetches.clear();
        self.in_flight_pictures = Unread::default();
        self.drop_images(true, cx);
        self.portrait = None;
        self.melting = false;
        self.pictured_for = None;
        self.pictured_scale = 0.;
        self.stale_blurs = true;
        self.picture_failed = false;
    }

    /// Whether the server reported this artist no longer exists.
    pub(crate) fn is_gone(&self) -> bool {
        self.gone
    }

    /// The page shown again, or put behind another: what changed while it
    /// was behind is read.
    pub(crate) fn seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        if !seen {
            self.scroll.update(cx, |scroll, _| scroll.settle());
            self.fetch_gen = self.fetch_gen.wrapping_add(1);
            self.fetches.clear();
            self.covers.cancel();
            self.header.cancel();
            self.melting = false;
            let cancelled = std::mem::take(&mut self.in_flight_pictures);
            self.read_unread.portrait |= cancelled.portrait;
            self.read_unread.blurs |= cancelled.blurs;
        }
        if self.gone {
            return;
        }
        if let Some(plays_only) = self.freshness.shown(seen) {
            self.read(plays_only, cx);
        }
    }

    /// Reads the page, or after a change of plays alone only their songs
    /// and your history with them.
    fn read(&mut self, plays_only: bool, cx: &mut Context<Self>) {
        if self.reading.is_some() {
            self.freshness.defer(plays_only);
            return;
        }
        let plays_only = plays_only && !self.whole_wanted;
        self.whole_wanted = !plays_only;
        if let Some(problem) = &mut self.problem {
            problem.retrying = true;
            cx.notify();
        }
        let client = Arc::clone(&self.net.client);
        let artist_id: ritornel_contract::ArtistId = self.artist_id.into();
        let read = self.net.rt().spawn(async move {
            let loose = read_whole::<TracksList, TrackRow>(
                &client,
                filter(Predicate::All {
                    of: vec![Predicate::ByArtist { artist_id }, Predicate::NoRecord],
                }),
                None,
                false,
            );
            let history_p = HistoryArtistParams {
                artist_id: Some(artist_id),
                key: None,
            };
            let history = client.call::<HistoryArtist>(&history_p);
            if plays_only {
                let (loose, history) = tokio::join!(loose, history);
                let loose = loose?;
                let history = history.ok();
                let songs_rev = loose.library_revision;
                let min_rev = history
                    .as_ref()
                    .map_or(songs_rev, |h| songs_rev.min(h.library_revision));
                return Ok::<_, ritornel_client::Error>(Read {
                    artist: None,
                    shelves: None,
                    revision: min_rev,
                    songs_revision: Some(songs_rev),
                    catalog_revision: None,
                    songs: loose.items,
                    history,
                });
            }
            let artist_p = ArtistGetParams { artist_id };
            let (artist, records, loose, history) = tokio::join!(
                client.call::<ArtistsGet>(&artist_p),
                read_whole::<AlbumsList, AlbumTile>(
                    &client,
                    filter(Predicate::WithArtist { artist_id }),
                    Some(SortKey::Discography),
                    true,
                ),
                loose,
                history
            );
            let (artist, records, loose) = (artist?, records?, loose?);
            let history = history.ok();
            let songs_rev = loose.library_revision;
            let library_rev = [artist.library_revision, records.library_revision, songs_rev]
                .into_iter()
                .chain(history.as_ref().map(|h| h.library_revision))
                .min()
                .unwrap_or(songs_rev);
            let catalog_rev = artist
                .catalog_revision
                .min(records.catalog_revision)
                .min(loose.catalog_revision);
            Ok(Read {
                revision: library_rev,
                artist: Some(artist),
                shelves: Some(shelve(&records.items, &records.sections)),
                songs_revision: Some(songs_rev),
                catalog_revision: Some(catalog_rev),
                songs: loose.items,
                history,
            })
        });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            this.update(cx, |page, cx| {
                page.reading = None;
                match answer {
                    Ok(Ok(read)) => {
                        // The records are what a whole read adds: until
                        // they come, one is still wanted.
                        if read.shelves.is_some() {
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

    /// The artist is no longer in the library: drop stale data and tell the
    /// shell so it can fall back cleanly.
    fn vanished(&mut self, cx: &mut Context<Self>) {
        self.gone = true;
        self.page = None;
        self.shelves.clear();
        self.history = None;
        self.problem = None;
        self.whole_wanted = false;
        self.fetch_gen = self.fetch_gen.wrapping_add(1);
        self.fetches.clear();
        self.covers.cancel();
        self.portrait = None;
        self.melting = false;
        self.release_images(cx);
        self.tracks.update(cx, |tracks, cx| tracks.clear(cx));
        cx.emit(ArtistEvent::Gone);
    }

    /// A read failed. A page already read stays as it was.
    fn unreadable(&mut self, detail: String) {
        if self.page.is_none() {
            let now = crate::away::now_ms();
            self.problem = Some(Problem::after(self.problem.as_ref(), detail, now));
        }
    }

    fn took(&mut self, read: Read, cx: &mut Context<Self>) {
        self.revision = self.revision.max(read.revision);
        if let Some(catalog_revision) = read.catalog_revision {
            self.catalog_revision = self.catalog_revision.max(catalog_revision);
        }
        if let Some(history) = read.history {
            self.history = Some(history);
        }
        if let Some(artist) = read.artist {
            if let Some(name) = &artist.artist.name {
                self.name = name.clone().into();
            }
            if self.page.as_ref().and_then(|p| p.header_image_id) != artist.header_image_id {
                self.header.reset(None, cx);
            }
            self.page = Some(artist);
        }
        if let Some(shelves) = read.shelves {
            self.shelves = shelves;
            self.measured_area = 0.;
        }
        let context = PlayContext::of(ContextKind::Artist, Some(self.artist_id));
        let songs_rev = read.songs_revision.unwrap_or(self.revision);
        self.tracks.update(cx, |tracks, cx| {
            tracks.set(read.songs, songs_rev, None, context, cx)
        });
        self.problem = None;
    }

    /// Reads a cover at `px` pixels, once, and keeps it. One that could not
    /// be read is asked for again after a while.
    fn want(&mut self, art: Id, px: u32, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        let image = if let Some(image) = self.covers.get(art, px) {
            Some(image)
        } else {
            let net = Arc::clone(&self.net);
            self.covers
                .fetch(&net, art, px, cx, |page| &mut page.covers);
            self.covers.get_any(art)
        };
        let exact = self.covers.contains(art, px);
        crate::waits::drawn("artist", art, px, exact);
        image
    }

    /// Makes the portrait for its box, `size` device pixels, off the UI
    /// thread, one at a time. One made for a size the box no longer has, or
    /// from a portrait since replaced, is let go and the next is made for the
    /// size the box has then; so is the one a new one replaces, so a window
    /// resized narrow does not leave one behind at every width.
    fn melt(&mut self, size: PortraitBox, cx: &mut Context<Self>) {
        self.wanted = Some(size);
        let Some(source) = &self.portrait else { return };
        if self.melting || self.melted.as_ref().is_some_and(|made| made.0 == size) {
            return;
        }
        self.melting = true;
        let generation = self.fetch_gen;
        let source = Arc::clone(source);
        let from = Arc::clone(&source);
        let made = self.net.rt().spawn(crate::covers::decode(move || {
            Some(if size.round {
                banner::round(&source, size.width, size.height)
            } else {
                banner::melted(&source, size.width, size.height)
            })
        }));
        self.fetches.push(made.abort_handle());
        cx.spawn(async move |this, cx| {
            let made = made.await.ok().flatten();
            this.update(cx, |page, cx| {
                if page.fetch_gen != generation {
                    return;
                }
                page.melting = false;
                let current = page
                    .portrait
                    .as_ref()
                    .is_some_and(|portrait| Arc::ptr_eq(portrait, &from));
                if let Some(image) = made
                    && current
                    && page.wanted == Some(size)
                {
                    // Made while a copy of it travels, it is shown whole when
                    // it lands, not faded in again.
                    let since = page.melted.as_ref().map_or_else(
                        || {
                            let now = Instant::now();
                            if page.portrait_away {
                                now.checked_sub(std::time::Duration::from_millis(300))
                                    .unwrap_or(now)
                            } else {
                                now
                            }
                        },
                        |made| made.2,
                    );
                    if let Some((_, old, _)) = page.melted.replace((size, Arc::new(image), since)) {
                        crate::covers::drop_unshared(old, None, cx);
                    }
                }
                // The next render makes the one wanted now, if this was not it.
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Lets the portrait go, and the one made from it. While the window is
    /// drawing, GPUI holds it apart from its others, and lets an image go
    /// from it only when it is handed the window.
    fn forget_portrait(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.portrait = None;
        if let Some((_, old, _)) = self.melted.take() {
            crate::covers::drop_unshared(old, window, cx);
        }
    }

    /// The portrait and the blurs for the banner and wash. Without a
    /// picture, the colours come from the artist name.
    fn pictures(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(artist) = &self.page else { return };
        let (art, wants_portrait) = (artist.artist.image_id, artist.artist.portrait);
        let scale = window.scale_factor();
        if self.pictured_for == Some((art.map(Into::into), wants_portrait)) {
            // On another display, read sharp there first, so that what is
            // asked for again below is asked for at its scale, and once.
            let sharpened = self.pictured_scale != scale;
            let portrait_read = sharpened && self.sharpen(art.map(Into::into), scale, cx);
            // Those that failed this time, and only those, are asked for
            // again, once.
            let again = std::mem::take(&mut self.read_unread);
            if let Some(art) = art {
                if again.portrait && !portrait_read {
                    self.read_portrait(art.into(), scale, cx);
                }
                if again.blurs {
                    self.read_blurs(art.into(), window, cx);
                }
            }
            return;
        }
        self.pictured_for = Some((art.map(Into::into), wants_portrait));
        self.pictured_scale = scale;
        self.unread = Unread::default();
        self.read_unread = Unread::default();
        self.in_flight_pictures = Unread::default();
        self.stale_blurs = true;
        // A portrait of another picture, or of none, is not kept meanwhile.
        self.forget_portrait(Some(window), cx);
        self.picture_failed = false;
        self.missing_blur = false;
        let Some(art) = art else {
            self.blur_read += 1;
            self.soft_blurs(blur_radii(window), Some(window), cx);
            return;
        };
        self.read_portrait(art.into(), scale, cx);
        self.read_blurs(art.into(), window, cx);
    }

    /// A read of `picture` came back, `failed` this time or not, having
    /// begun when `returns` counted `since`. One that failed is asked for
    /// again: at the next draw if a session began or the hub came back
    /// since it began, else when that next happens.
    fn came_back(&mut self, picture: Picture, failed: bool, since: u64) {
        *self.unread.of(picture) = failed;
        if failed && since != self.returns {
            *self.read_unread.of(picture) = true;
        }
    }

    /// The blurs of their picture for the banner and the wash, read
    /// together. Where another picture's are shown, or none, one the server
    /// cannot make, or that could not be read for now, gives soft colour
    /// from their name instead; otherwise what is shown stays.
    fn read_blurs(&mut self, art: Id, window: &Window, cx: &mut Context<Self>) {
        self.blur_read += 1;
        let blur_read = self.blur_read;
        let generation = self.fetch_gen;
        let since = self.returns;
        self.in_flight_pictures.blurs = true;
        #[cfg(test)]
        {
            self.pictures_in_flight += 1;
        }
        let radii = blur_radii(window);
        let http = Arc::clone(&self.net.art);
        let dark = theme::dark();
        let blurs = self
            .net
            .rt()
            .spawn(async move { crate::blur::fetch_page(&http, art, radii, dark).await });
        self.fetches.push(blurs.abort_handle());
        cx.spawn(async move |this, cx| {
            let blurs = blurs.await.ok();
            this.update(cx, |page, cx| {
                #[cfg(test)]
                {
                    page.pictures_in_flight -= 1;
                }
                let Some(blurs) = blurs else {
                    return;
                };
                // Too late: the page left or asked for its pictures again since.
                if page.fetch_gen != generation || page.blur_read != blur_read {
                    return;
                }
                page.in_flight_pictures.blurs = false;
                page.missing_blur = blurs == Err(NoArt::Missing);
                page.came_back(Picture::Blurs, blurs == Err(NoArt::Failed), since);
                match blurs {
                    Ok(images) => {
                        crate::blur::replace_page(
                            &mut page.banner_blur,
                            &mut page.blur,
                            images,
                            None,
                            cx,
                        );
                        page.stale_blurs = false;
                    }
                    // A picture the server cannot make (one in a format it
                    // does not read) is no picture: the page takes its
                    // colour from their name, rather than no colour.
                    Err(_) if page.stale_blurs => {
                        page.soft_blurs(radii, None, cx);
                    }
                    Err(_) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // Allow for a picture twice as tall as it is wide in the 380-point box.
    // Reserve the 2048-pixel bucket for wide headers.
    fn portrait_bucket(&self, scale: f32) -> u32 {
        let sizes = &self.net.image_sizes;
        let end = sizes.partition_point(|&size| size <= 1024);
        crate::net::bucket_in(sizes.split_at(end).0, (2. * 380. * scale).ceil() as u32)
    }

    /// Fetch a sharper portrait only when the scale needs a different image bucket.
    fn sharpen(&mut self, art: Option<Id>, scale: f32, cx: &mut Context<Self>) -> bool {
        let before = self.pictured_scale;
        self.pictured_scale = scale;
        let Some(art) = art else { return false };
        let sharper =
            !self.picture_failed && self.portrait_bucket(before) != self.portrait_bucket(scale);
        if sharper {
            self.read_portrait(art, scale, cx);
        }
        sharper
    }

    /// Their portrait, read for the display's `scale`. Read again sharper for
    /// another display, the one shown stays until one is made from it, and
    /// stays if it cannot be read.
    fn read_portrait(&mut self, art: Id, scale: f32, cx: &mut Context<Self>) {
        self.portrait_read += 1;
        let asked = self.portrait_read;
        let generation = self.fetch_gen;
        let since = self.returns;
        self.in_flight_pictures.portrait = true;
        #[cfg(test)]
        {
            self.pictures_in_flight += 1;
        }
        let http = Arc::clone(&self.net.art);
        let bucket = self.portrait_bucket(scale);
        let read = self.net.rt().spawn(async move {
            let bytes = http.get(art, bucket).await?;
            crate::covers::decode(move || crate::covers::decode_picture(&bytes))
                .await
                .ok_or(NoArt::Missing)
        });
        self.fetches.push(read.abort_handle());
        cx.spawn(async move |this, cx| {
            let source = read.await.ok();
            this.update(cx, |page, cx| {
                #[cfg(test)]
                {
                    page.pictures_in_flight -= 1;
                }
                let Some(source) = source else {
                    return;
                };
                // Too late: the page left, shows another picture now, or a later
                // read was asked for, for another display.
                if page.fetch_gen != generation
                    || page.pictured_for.map(|(at, _)| at) != Some(Some(art))
                    || page.portrait_read != asked
                {
                    return;
                }
                page.in_flight_pictures.portrait = false;
                let again = page.portrait.is_some();
                match source {
                    Ok(source) => {
                        // The same picture read sharper is made again from
                        // this at the next render; the one shown stays until then.
                        if let Some(made) = page.melted.as_mut().filter(|_| again) {
                            made.0.width = 0;
                        }
                        page.portrait = Some(Arc::new(source));
                        page.picture_failed = false;
                        page.came_back(Picture::Portrait, false, since);
                    }
                    // Read sharper for another display: the one shown stays.
                    Err(failed) if again => {
                        page.came_back(Picture::Portrait, failed == NoArt::Failed, since);
                    }
                    Err(failed) => {
                        page.forget_portrait(None, cx);
                        page.picture_failed = true;
                        page.came_back(Picture::Portrait, failed == NoArt::Failed, since);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Soft colour from their name for the banner's blur and the wash's.
    fn soft_blurs(
        &mut self,
        radii: (usize, usize),
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.stale_blurs = false;
        let images = crate::blur::soft_page(&self.name, radii, theme::dark());
        crate::blur::replace_page(&mut self.banner_blur, &mut self.blur, images, window, cx);
    }

    /// Whether it is ready to be seen: what it shows read, and its picture there.
    pub(crate) fn ready(&self) -> bool {
        self.page.as_ref().is_some_and(|page| {
            (page.artist.image_id.is_none() || self.blur.is_some())
                && (page.artist.image_id.is_none() || self.melted.is_some() || self.picture_failed)
        }) || self.problem.is_some()
    }

    /// Whether the artist has a picture to stand at the banner's right end:
    /// their portrait, or the cover that stands in for it.
    pub(crate) fn expects_portrait(&self) -> bool {
        self.page
            .as_ref()
            .is_some_and(|page| page.artist.image_id.is_some())
            && !self.picture_failed
    }

    /// The portrait as the banner shows it, once it is made.
    pub(crate) fn portrait(&self) -> Option<Arc<RenderImage>> {
        self.melted.as_ref().map(|(_, image, _)| Arc::clone(image))
    }

    /// What its colour is borrowed from: the same again changes nothing.
    pub(crate) fn wash_key(&self) -> String {
        match self.page.as_ref().and_then(|page| page.artist.image_id) {
            Some(art) => format!("art:{art}"),
            None => format!("artist:{}", self.artist_id),
        }
    }

    /// A click on the `n`th of their records, as a script asks.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn open_record(&mut self, n: usize, cx: &mut Context<Self>) {
        let Some(tile) = self.shelves.iter().flat_map(|s| &s.records).nth(n) else {
            return;
        };
        let row = Arc::new(TileRow::of_album(tile.clone()));
        let image = tile
            .image_id
            .and_then(|art| self.covers.get_any(art.into()));
        let lift = record::Lift::of(&self.landings, row.id, image);
        cx.emit(ArtistEvent::Open(row, lift));
    }

    /// Up to all the artists, as the banner's way back goes.
    pub(crate) fn up(&mut self, cx: &mut Context<Self>) {
        cx.emit(ArtistEvent::Up(self.artist_id));
    }

    /// Play or queue the artist’s songs in album order, or shuffle them.
    fn play_all(&mut self, doing: Doing, cx: &mut Context<Self>) {
        let many = Many::Artist {
            id: self.artist_id,
            name: self.name.to_string(),
        };
        self.player
            .update(cx, |player, cx| player.many(many, doing, cx));
    }

    /// One record of a shelf.
    #[allow(clippy::too_many_arguments)]
    fn card(
        &mut self,
        id: ElementId,
        tile: &AlbumTile,
        side: f32,
        words: Words,
        appears: bool,
        fetch: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let scale = window.scale_factor();
        let title = tile.title.clone().unwrap_or_else(|| "Untitled".to_owned());
        let credit = tile
            .artist_credit
            .as_ref()
            .map(|credit| credit.text.clone());
        // The line under it: the year it first came out and how many
        // tracks; for a record of others, whose it is.
        let sub = if appears {
            [credit.clone(), tile.year.map(|year| year.to_string())]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ")
        } else {
            [
                tile.year.map(|year| year.to_string()),
                (tile.track_count > 0).then(|| plural(tile.track_count, "track")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
        };
        let picture = match tile.image_id {
            // The first shelf's covers are read at 220 points, the rest at 140.
            // Cards far outside the viewport keep no image reference so their
            // covers age out and stay inside the page's cover byte budget.
            Some(art) if fetch => {
                let read_at = if side > CARD {
                    FEATURED_COVER
                } else {
                    SHELF_COVER
                };
                let px = (read_at * scale).ceil() as u32;
                self.want(art.into(), px, cx)
            }
            Some(_) => None,
            None => {
                fetch.then(|| theme::soft_cached(&format!("{title}{}", credit.unwrap_or_default())))
            }
        };
        let row = Arc::new(TileRow::of_album(tile.clone()));
        let landings = Rc::clone(&self.landings);
        let lifted = picture.clone();
        let carried = picture.clone();
        let card = record::card(
            id,
            record::Card {
                title: title.into(),
                sub,
                picture,
                side,
                words,
                landing: Some((Rc::clone(&self.landings), row.id)),
                menu: crate::menu::strength(
                    self.menued.as_ref(),
                    &crate::menu::record_key(tile.album),
                ),
            },
            window,
        )
        .on_click(cx.listener(move |_, _, _, cx| {
            let lift = record::Lift::of(&landings, row.id, lifted.clone());
            cx.emit(ArtistEvent::Open(Arc::clone(&row), lift));
        }));
        ritornel_ui::reveal_focus(crate::menu::on_record(
            crate::carry::record(card, tile, carried),
            tile,
        ))
    }

    /// Their records, each kind taking only the room it needs, as many
    /// side by side as fit across `area` points.
    fn records(
        &mut self,
        start: f32,
        area: f32,
        viewport: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let shelves = self.shelves.clone();
        let mut lines: Vec<Vec<(usize, f32)>> = Vec::new();
        let mut used = 0f32;
        for (at, Shelved { records, .. }) in shelves.iter().enumerate() {
            let step = if at == 0 {
                FIRST_CARD + 20.
            } else {
                CARD + 20.
            };
            let basis = records.len() as f32 * step - 20.;
            let wide = basis.min(area);
            match lines.last_mut() {
                Some(line) if used + SHELF_GAP + wide <= area => {
                    line.push((at, wide));
                    used += SHELF_GAP + wide;
                }
                _ => {
                    lines.push(vec![(at, wide)]);
                    used = wide;
                }
            }
        }
        let scroll = self.scroll.read(cx);
        let view_min = scroll.top() - viewport;
        let view_max = scroll.top() + 2. * viewport;
        let head = scroll
            .head()
            .filter(|_| (self.measured_area - area).abs() <= 1.);
        let mut y_min = start;
        let mut y_max = start;
        let mut out = div()
            .debug_selector(|| "artist-records".into())
            .flex()
            .flex_col()
            .gap(px(PART_GAP));
        for line in lines {
            let mut row = div().flex().items_start().gap(px(SHELF_GAP));
            let mut line_min = 0f32;
            let mut line_max = 0f32;
            for (at, wide) in line {
                let Some(Shelved {
                    shelf,
                    heading,
                    records,
                }) = shelves.get(at)
                else {
                    continue;
                };
                let first = at == 0;
                let track = if first { FIRST_CARD } else { CARD };
                // The room left over goes between the records.
                let columns = (((wide + 20.) / (track + 20.)).floor() as usize).max(1);
                let gap = if columns > 1 {
                    (wide - columns as f32 * track) / (columns - 1) as f32
                } else {
                    20.
                };
                let words = if first {
                    Words {
                        title: 14.5,
                        sub: 13.,
                        weight: 600.,
                    }
                } else {
                    Words {
                        title: 13.5,
                        sub: 12.5,
                        weight: 600.,
                    }
                };
                let row_gap = if first { 26. } else { 22. };
                let min_step = track + 26. + row_gap;
                let max_step = track + 76. + row_gap;
                let heading_h = 40.;
                let shelf_rows = records.len().div_ceil(columns);
                line_min = line_min.max(heading_h + shelf_rows as f32 * min_step);
                line_max = line_max.max(heading_h + shelf_rows as f32 * max_step);
                // The rows are made here, `columns` to a row, rather than
                // left to wrapping: the gap is rounded to the screen's
                // pixels, and a row rounded a hair wider than `wide` would
                // wrap its last record and leave a hole where it stood.
                let mut cards = div().w(px(wide)).flex().flex_col().gap(px(row_gap));
                let mut cards_row = div().flex().gap(px(gap));
                let appears = shelf.as_ref() == Some(&Shelf::AppearsOn);
                for (index, tile) in records.iter().enumerate() {
                    if index > 0 && index % columns == 0 {
                        cards = cards.child(cards_row);
                        cards_row = div().flex().gap(px(gap));
                    }
                    let near = if let Some(head) = head
                        && let Some(bounds) = self.landings.bounds(tile.album.id())
                    {
                        let card_top = f32::from(bounds.origin.y) - head;
                        let card_bottom = card_top + f32::from(bounds.size.height);
                        card_bottom >= view_min && card_top <= view_max
                    } else {
                        let row_index = (index / columns) as f32;
                        let row_top_min = y_min + heading_h + row_index * min_step;
                        let row_bottom_max = y_max + heading_h + (row_index + 1.) * max_step;
                        row_bottom_max >= view_min && row_top_min <= view_max
                    };
                    cards_row = cards_row.child(self.card(
                        card_id(shelf.as_ref(), at, index),
                        tile,
                        track,
                        words,
                        appears,
                        near,
                        window,
                        cx,
                    ));
                }
                cards = cards.child(cards_row);
                row = row.child(
                    div()
                        .w(px(wide))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .mb(px(14.))
                                .child(record::heading(heading.clone(), window)),
                        )
                        .child(cards),
                );
            }
            y_min += line_min + PART_GAP;
            y_max += line_max + PART_GAP;
            out = out.child(row);
        }
        self.measured_area = area;
        out
    }

    /// The other names that files give them.
    fn aliases(&self, page: &ArtistPage, cx: &gpui::App) -> Option<gpui::Div> {
        let line = div()
            .debug_selector(|| "also-tagged-as".into())
            .mt(px(PART_GAP))
            .flex()
            .flex_wrap()
            .items_center()
            .text_size(px(13.))
            .line_height(gpui::relative(1.6))
            .text_color(theme::dim())
            .child("Also tagged as:\u{a0}");
        let aliases = page.also_tagged_as.iter().enumerate().map(|(at, alias)| {
            let joined = Joined::Artists([page.artist.artist_id, alias.artist_id]);
            let id = ("keep-separate", at);
            let dot = (at > 0).then(|| div().text_color(theme::faint()).child("\u{a0}·\u{a0}"));
            div()
                .flex()
                .items_center()
                .children(dot)
                .child(div().text_color(theme::ink()).child(alias.name.clone()))
                .children(separate::button(id, &alias.name, joined, &self.net, cx))
        });
        (!page.also_tagged_as.is_empty()).then(|| line.children(aliases))
    }

    /// Your history with them: the picture of your years, and the records
    /// you played most, under it or, `across`, beside it. With no dated
    /// play there is no picture, but the records still rank, undated plays
    /// and all. `None` when there is neither.
    fn history(
        &mut self,
        history: &HistoryOf,
        across: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let title = format!("You and {}", self.name);
        let color = self.page.as_ref().and_then(|page| page.dominant_color);
        let picture = pictured(Some(history)).map(|(history, span)| {
            record::years(title.clone(), &history.years, span, color, 132., window)
        });
        let records =
            (!history.records.is_empty()).then(|| self.played(&history.records, window, cx));
        Some(match (picture, records) {
            (None, None) => return None,
            (Some(picture), None) => picture,
            (None, Some(records)) => div()
                .flex()
                .flex_col()
                .child(div().mb(px(14.)).child(record::heading(title, window)))
                .child(records),
            (Some(picture), Some(records)) if across => div()
                .flex()
                .items_start()
                .gap(px(48.))
                .child(div().flex_1().max_w(px(620.)).child(picture))
                .child(
                    div()
                        .min_w(px(260.))
                        .max_w(px(420.))
                        .flex_1()
                        .mt(px(39.))
                        .child(records),
                ),
            (Some(picture), Some(records)) => picture.child(div().mt(px(14.)).child(records)),
        })
    }

    /// The records played most, each with the year it was most yours.
    fn played(
        &mut self,
        records: &[RecordPlayed],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let scale = window.scale_factor();
        let mut list = div()
            .max_w(px(620.))
            .mx(px(-8.))
            .flex()
            .flex_col()
            .gap(px(1.));
        for (at, played) in records.iter().enumerate() {
            let tile = &played.tile;
            let title = tile.title.clone().unwrap_or_else(|| "Untitled".to_owned());
            let picture = match tile.image_id {
                Some(art) => self.want(art.into(), (SMALL_COVER * scale).ceil() as u32, cx),
                None => Some(theme::soft_cached(&format!(
                    "{title}{}",
                    tile.artist_credit
                        .as_ref()
                        .map_or("", |credit| credit.text.as_str())
                ))),
            };
            let row = Arc::new(TileRow::of_album(tile.clone()));
            let row_id = row.id;
            let landings = Rc::clone(&self.landings);
            let lifted = picture.clone();
            // A record played most, as a record has its menu; while it is
            // open the row wears the menu's fill.
            let shown =
                crate::menu::strength(self.menued.as_ref(), &format!("played:{}", tile.album.id()));
            let (album, named, credit) = (tile.album, title.clone(), tile.artist_credit.clone());
            list = list.child(ritornel_ui::reveal_focus(
                div()
                    .id(("played", at))
                    .h(px(42.))
                    .px(px(8.))
                    .rounded(px(9.))
                    .keyboard_button(title.clone(), theme::focus_ring())
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(13.5))
                    .hover(theme::hovered)
                    .active(theme::pressed)
                    .when(shown > 0., |row| row.bg(crate::menu::fill(shown)))
                    .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                        cx.stop_propagation();
                        let entries =
                            crate::menu::record_entries(album, &named, credit.as_ref(), cx);
                        let key = format!("played:{}", album.id());
                        crate::menu::popup(key, entries, event.position, window, cx);
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        let lift = record::Lift::of_elsewhere(&landings, row.id, lifted.clone());
                        cx.emit(ArtistEvent::Open(Arc::clone(&row), lift));
                    }))
                    .child(
                        div()
                            .relative()
                            .size(px(30.))
                            .flex_none()
                            .rounded(px(5.))
                            .bg(theme::fill())
                            .children(picture.map(|picture| theme::art_image(picture, 30., 5., 1.)))
                            .child(self.landings.mark_elsewhere(row_id)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight(550.))
                            .child(title),
                    )
                    .children(played.peak_year.map(|year| {
                        div()
                            .flex_none()
                            .text_size(px(12.5))
                            .text_color(theme::faint())
                            .font_features(crate::bar::tabular())
                            .child(format!("most in {year}"))
                    })),
            ));
        }
        list
    }
}

/// A record's card, by its shelf's word, or the shelf's place on the page
/// where it has none, and its place on the shelf: never the same for two
/// shelves, whether this app knows them or not.
fn card_id(shelf: Option<&Shelf>, at: usize, index: usize) -> ElementId {
    match shelf {
        Some(shelf) => (SharedString::from(shelf.as_str().to_owned()), index).into(),
        None => ElementId::NamedChild(
            Arc::new(ElementId::Integer(at as u64)),
            index.to_string().into(),
        ),
    }
}

fn gutter(width: f32) -> f32 {
    ((width - MEASURE) / 2.).round().max(40.)
}

impl Render for Artist {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.covers.begin_frame();
        let pixels = window.scale_factor();
        let sizes = COVER_PTS.map(|pt| (pt * pixels).ceil() as u32);
        self.covers.set_sizes(&sizes);
        crate::waits::frame("artist");
        self.pictures(window, cx);
        self.menued = crate::menu::marked(window, cx);
        let (width, viewport) = viewport_of(window);
        let header_id = self.page.as_ref().and_then(|p| p.header_image_id);
        let header = header_id.and_then(|id| {
            let bucket = self
                .net
                .bucket((width.max(3. * banner::HEIGHT) * pixels).ceil() as u32);
            self.header.set_sizes(&[bucket]);
            self.header
                .fetch(&self.net, id.into(), bucket, cx, |page| &mut page.header);
            self.header.get_any(id.into())
        });
        // The portrait for its box in the banner, made again when that changes.
        self.melt(
            PortraitBox {
                width: (banner::portrait_wide(width) * pixels).round() as u32,
                height: (banner::HEIGHT * pixels).round() as u32,
                round: header.is_some(),
            },
            cx,
        );
        // With Up next moving the page over, the page keeps to the room left
        // of the card; the banner still runs to the window's edge.
        let rail = crate::upnext::rail(cx);
        let gutter = gutter(width - rail);
        let content = width - rail - 2. * gutter;
        let frame = self
            .scroll
            .update(cx, |scroll, cx| scroll.frame(viewport, window, cx));
        let mut animating = frame.animating;
        let top = frame.shown;

        let start = banner::HEIGHT + banner::BELOW;
        let mut body = div()
            .pl(px(gutter))
            .pr(px(gutter + rail))
            .w(px(width))
            .flex()
            .flex_col();
        let history = self.history.clone();
        if let Some(problem) = &self.problem {
            body = body.child(div().my(px(8.)).child(problem.notice(
                "This artist could not be read.",
                cx.listener(|page, _, _, cx| page.read(false, cx)),
            )));
        } else if let Some(page) = &self.page {
            let aliases = self.aliases(page, cx);
            let credits =
                credit::artist(page.portrait_source.as_ref(), page.header_source.as_ref());
            let counts: Vec<usize> = self
                .shelves
                .iter()
                .map(|shelved| shelved.records.len())
                .collect();
            let beside = history_beside(content, &counts, has_history(history.as_ref()));
            let across = !beside && content >= HISTORY_ACROSS;
            let column = history_column(content);
            let area = if beside {
                content - HISTORY_GAP - column
            } else {
                content
            };
            let records = self.records(start, area, viewport, window, cx);
            let songs = if self.tracks.read(cx).is_empty() {
                None
            } else {
                // As many columns as fit at 480 points or more, running down
                // each in turn; in one, no wider than 920.
                let columns = song_columns(area);
                self.tracks.update(cx, |tracks, _| {
                    tracks.columns = columns;
                    tracks.width = if columns > 1 { area } else { area.min(920.) };
                });
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .mb(px(14.))
                                .child(record::heading("Other songs", window)),
                        )
                        .child(self.tracks.clone()),
                )
            };
            let history_part = history
                .as_ref()
                .and_then(|history| self.history(history, across, window, cx));
            if beside {
                // The column stays under the banner's strip as the records
                // scroll, until what it stands beside has gone by.
                let room = (self.beside_height.get() - self.column.get()).max(0.);
                let stays = (frame.top + STAYS_AT - start).clamp(0., room);
                let column_height = Rc::clone(&self.column);
                let left_height = Rc::clone(&self.beside_height);
                body = body.child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(HISTORY_GAP))
                        .child(
                            div()
                                .relative()
                                .w(px(area))
                                .flex()
                                .flex_col()
                                .gap(px(PART_GAP))
                                .child(records)
                                .children(songs)
                                .child(
                                    canvas(
                                        move |bounds, _, _| {
                                            left_height.set(f32::from(bounds.size.height))
                                        },
                                        |_, (), _, _| {},
                                    )
                                    .absolute()
                                    .size_full(),
                                ),
                        )
                        .children(history_part.map(|part| {
                            div()
                                .relative()
                                .top(px(stays))
                                .w(px(column))
                                .child(part)
                                .child(
                                    canvas(
                                        move |bounds, _, _| {
                                            column_height.set(f32::from(bounds.size.height))
                                        },
                                        |_, (), _, _| {},
                                    )
                                    .absolute()
                                    .size_full(),
                                )
                        })),
                );
            } else {
                body = body
                    .child(records)
                    .children(history_part.map(|part| div().mt(px(PART_GAP)).child(part)))
                    .children(songs.map(|songs| songs.mt(px(PART_GAP))));
            }
            body = body.children(aliases).children(credits);
        }

        let page_content = div()
            .flex()
            .flex_col()
            .child(div().flex_none().h(px(start)))
            .child(body)
            .child(div().h(px(48.)).flex_none());

        let artist = self.page.as_ref();
        let facts = artist.map_or_else(String::new, |artist| {
            let counts: Vec<(Option<Shelf>, u64)> = self
                .shelves
                .iter()
                .map(|shelved| (shelved.shelf.clone(), shelved.records.len() as u64))
                .collect();
            artist_facts(&counts, artist.artist.track_count)
        });
        let banner = Banner {
            choose_pictures: artist.is_some() && crate::artwork::can_choose(&self.net),
            title: self.name.clone(),
            facts,
            release: None,
            year: None,
            up_label: "Artists".into(),
            playable: artist.is_some_and(|artist| artist.artist.track_count > 0),
            backdrop: self.banner_blur.clone(),
            color: theme::deep(artist.and_then(|artist| artist.dominant_color)),
            artist: Some(artist.map_or(self.artist_id.into(), |p| p.artist.artist_id)),
            header,
            expects_portrait: self.expects_portrait(),
            portrait: self
                .melted
                .as_ref()
                .filter(|_| !self.portrait_away)
                .map(|(_, image, since)| (Arc::clone(image), *since)),
            picture: (self.look.picture, self.look.scale),
            line: None,
        };
        let actions = Actions {
            up: Rc::new(|page: &mut Self, cx: &mut Context<Self>| page.up(cx)),
            play: Rc::new(Self::play_all),
        };
        let (banner, coming) =
            banner.render(top, width, gutter, gutter + rail, &actions, window, cx);
        animating |= coming;
        if animating {
            window.request_animation_frame();
        }
        let body_opacity = self.look.body;
        ScrollView::new(
            "artist",
            self.scroll.clone(),
            width,
            theme::scrollbar(),
            ritornel_ui::tab_group(1, page_content),
        )
        .wheel_reader(crate::elastic::wheel)
        .aria_label("Artist")
        .top_inset(crate::banner::STRIP)
        .transition(self.look.hop, body_opacity)
        .scrollbar_inset(crate::upnext::scrollbar_inset(cx))
        .wrap_content(move |area| {
            // Only the part below the header can paint or answer input.
            let mask = (banner::HEIGHT - top).max(banner::STRIP);
            let content = div()
                .debug_selector(|| "artist-scrolled".into())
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
                .child(crate::frost::faded(self.look.banner, banner)),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use ritornel_contract::{ArtistId, ImageId};
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;
    use crate::link::{Link, LinkEvent};

    const ARTIST: Id = Id::from_bytes([1; 16]);
    /// Their picture, which the pictures' server has.
    const PICTURE: Id = Id::from_bytes([2; 16]);
    /// A picture the pictures' server has none of.
    const NONE: Id = Id::from_bytes([3; 16]);
    const HEADER: Id = Id::from_bytes([4; 16]);
    /// Portraits and blurs use separate buckets. No thumbnail is needed.
    const SIZES: [u32; 3] = [64, crate::blur::SIDE, 1024];
    const FACE: u32 = 64;
    const PORTRAIT: u32 = 1024;
    const BLURS: u32 = crate::blur::SIDE;

    /// A server of pictures on loopback, over HTTP as the app reads them.
    /// By default it has every picture but `NONE`. It fails a request for
    /// a size in `failing` when it comes, as a satellite does whose hub has
    /// gone. It holds its answer to a size in `held` until that size is
    /// let go. It counts the requests for each picture at each size.
    #[derive(Clone)]
    pub(crate) struct Pictures {
        asked: Arc<Mutex<HashMap<(String, u32), usize>>>,
        unanswered: Arc<AtomicUsize>,
        missing: Arc<Mutex<HashSet<String>>>,
        failing: Arc<Mutex<HashSet<u32>>>,
        held: Arc<tokio::sync::watch::Sender<HashSet<u32>>>,
    }

    impl Pictures {
        /// Starts it, and says where it listens.
        pub(crate) fn start() -> (Self, std::net::SocketAddr) {
            let pictures = Self {
                asked: Arc::default(),
                unanswered: Arc::default(),
                missing: Arc::default(),
                failing: Arc::default(),
                held: Arc::new(tokio::sync::watch::Sender::new(HashSet::new())),
            };
            pictures.missing(&[NONE]);
            let rt = crate::net::rt();
            let bound = rt.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                Ok::<_, std::io::Error>((listener.local_addr()?, listener))
            });
            assert!(bound.is_ok(), "no port for the pictures");
            let Ok((address, listener)) = bound else {
                return (pictures, std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
            };
            let serving = pictures.clone();
            rt.spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serving.clone().serve(stream));
                }
            });
            (pictures, address)
        }

        /// Answers each request on one connection, kept alive.
        async fn serve(self, stream: tokio::net::TcpStream) {
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            loop {
                let mut first = String::new();
                if read.read_line(&mut first).await.unwrap_or(0) == 0 {
                    return;
                }
                loop {
                    let mut header = String::new();
                    if read.read_line(&mut header).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if header == "\r\n" {
                        break;
                    }
                }
                // `GET /v1/images/{imageId}/{size}?token= HTTP/1.1`
                let path = first.split(' ').nth(1).unwrap_or_default();
                let path = path.split('?').next().unwrap_or_default();
                let mut parts = path.rsplit('/');
                let size: u32 = parts.next().and_then(|size| size.parse().ok()).unwrap_or(0);
                let art = parts.next().unwrap_or_default().to_owned();
                // What it answers is settled as the request comes, before
                // it is counted: a test that sees it counted can change
                // what the next is answered.
                let (status, body) = if lock(&self.missing).contains(&art) {
                    ("404 Not Found", Vec::new())
                } else if lock(&self.failing).contains(&size) {
                    ("503 Service Unavailable", Vec::new())
                } else {
                    ("200 OK", jpeg(art == ImageId::from(HEADER).to_string()))
                };
                let mut held = self.held.subscribe();
                self.unanswered.fetch_add(1, Ordering::SeqCst);
                *lock(&self.asked).entry((art.clone(), size)).or_default() += 1;
                let _ = held.wait_for(|held| !held.contains(&size)).await;
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let sent = write.write_all(head.as_bytes()).await.is_ok()
                    && write.write_all(&body).await.is_ok();
                self.unanswered.fetch_sub(1, Ordering::SeqCst);
                if !sent {
                    return;
                }
            }
        }

        pub(crate) fn missing(&self, ids: &[Id]) {
            *lock(&self.missing) = ids
                .iter()
                .map(|&id| ImageId::from(id).to_string())
                .collect();
        }

        pub(crate) fn fail(&self, sizes: &[u32]) {
            *lock(&self.failing) = sizes.iter().copied().collect();
        }

        pub(crate) fn hold(&self, sizes: &[u32]) {
            self.held.send_replace(sizes.iter().copied().collect());
        }

        /// How often `art` was asked for at `size`.
        pub(crate) fn asked(&self, art: Id, size: u32) -> usize {
            lock(&self.asked)
                .get(&(ImageId::from(art).to_string(), size))
                .copied()
                .unwrap_or(0)
        }

        pub(crate) fn all(&self) -> usize {
            lock(&self.asked).values().sum()
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn jpeg(wide: bool) -> Vec<u8> {
        let width = if wide { 192 } else { 64 };
        let picture = image::RgbImage::from_pixel(width, 64, image::Rgb([180, 110, 70]));
        let mut bytes = Vec::new();
        let encoded = image::codecs::jpeg::JpegEncoder::new(&mut bytes).encode_image(&picture);
        assert!(encoded.is_ok(), "the picture could not be made");
        bytes
    }

    /// A session with the artist's page to read, whose picture is `art`,
    /// on a satellite whose hub answers or not, reading pictures from
    /// `pictures`.
    fn session(art: Id, answers: bool, pictures: std::net::SocketAddr) -> Net {
        let (send, mut calls) = tokio::sync::mpsc::channel::<String>(64);
        let (answer, receive) = tokio::sync::mpsc::channel(64);
        let _runtime = crate::net::rt().enter();
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        crate::net::rt().spawn(async move {
            while let Some(text) = calls.recv().await {
                let Ok(ritornel_contract::Frame::Request(request)) =
                    ritornel_contract::Frame::decode(&text)
                else {
                    continue;
                };
                let outcome = match request.method.as_str() {
                    "artists.get" => Ok(json!({
                        "artistId": ArtistId::from(ARTIST),
                        "name": "Invented Artist",
                        "sortName": null,
                        "albumCount": 0,
                        "trackCount": 0,
                        "imageId": ImageId::from(art),
                        "portrait": true,
                        "dominantColor": null,
                        "libraryRevision": 1,
                        "catalogRevision": 1,
                    })),
                    "albums.list" => Ok(json!({
                        "total": 0, "offset": 0, "catalogRevision": 1, "libraryRevision": 1,
                        "items": [], "sections": [],
                    })),
                    "tracks.list" => Ok(json!({
                        "total": 0, "offset": 0, "catalogRevision": 1, "libraryRevision": 1,
                        "items": [],
                    })),
                    _ => Err(ritornel_contract::RpcError::new(
                        ritornel_contract::ErrorCode::Unsupported,
                        "not in this test",
                    )),
                };
                let frame = ritornel_contract::Frame::Response(ritornel_contract::Response {
                    id: Some(request.id),
                    outcome,
                });
                if answer.send(frame.encode()).await.is_err() {
                    return;
                }
            }
        });
        Net::satellite(client, answers).with_art(pictures, SIZES.to_vec())
    }

    /// The artist's page in a window, and the link it follows.
    fn open(
        net: Net,
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<Artist>, Entity<Link>, &mut gpui::VisualTestContext) {
        // The pictures come from the app's own network runtime, as they do
        // when it runs: from another thread. The clock stays the test's.
        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| {
            let player = cx.new(|cx| Player::unheard(&followed, cx));
            Artist::new(
                Arc::new(net),
                &followed,
                player,
                ARTIST,
                "Invented Artist".into(),
                cx,
            )
        });
        (page, link, cx)
    }

    /// Runs the window until `done` holds of the page.
    fn until(
        page: &Entity<Artist>,
        cx: &mut gpui::VisualTestContext,
        what: &str,
        done: impl Fn(&Artist) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(Instant::now() < deadline, "the page never {what}");
            cx.run_until_parked();
            if page.read_with(cx, |page, _| done(page)) {
                return;
            }
            std::thread::yield_now();
        }
    }

    /// Runs the window until every picture asked for has come back to the
    /// page and been taken in.
    fn settle(page: &Entity<Artist>, pictures: &Pictures, cx: &mut gpui::VisualTestContext) {
        until(page, cx, "took in its pictures", |page| {
            page.pictures_in_flight == 0 && pictures.unanswered.load(Ordering::SeqCst) == 0
        });
    }

    /// A minute of the test clock, a frame drawn each second, and whatever
    /// the page asked meanwhile taken in.
    fn wait_a_minute(page: &Entity<Artist>, pictures: &Pictures, cx: &mut gpui::VisualTestContext) {
        for _ in 0..60 {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.update(|window, _| window.refresh());
            settle(page, pictures, cx);
        }
    }

    fn say(link: &Entity<Link>, net: Net, cx: &mut gpui::VisualTestContext) {
        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(Arc::new(net))));
        cx.update(|window, _| window.refresh());
    }

    #[gpui::test]
    fn pictures_that_failed_while_the_hub_was_away_are_read_again_once(
        cx: &mut gpui::TestAppContext,
    ) {
        let (pictures, address) = Pictures::start();
        // Only the portrait fails. The blur must not be read again.
        pictures.fail(&[PORTRAIT]);
        let (page, link, cx) = open(session(PICTURE, false, address), cx);
        until(&page, cx, "asked for its pictures", |_| pictures.all() == 2);
        settle(&page, &pictures, cx);
        assert_eq!(
            page.read_with(cx, |page, _| page.unread),
            Unread {
                portrait: true,
                blurs: false
            }
        );
        wait_a_minute(&page, &pictures, cx);
        assert_eq!(pictures.all(), 2);

        // On return, retry just the failed portrait.
        pictures.fail(&[]);
        say(&link, session(PICTURE, true, address), cx);
        wait_a_minute(&page, &pictures, cx);
        assert_eq!(pictures.asked(PICTURE, FACE), 0);
        assert_eq!(pictures.asked(PICTURE, PORTRAIT), 2);
        assert_eq!(pictures.asked(PICTURE, BLURS), 1);
        let (shown, failed, left) = page.read_with(cx, |page, _| {
            (page.portrait.is_some(), page.picture_failed, page.unread)
        });
        assert!(shown && !failed);
        assert_eq!(left, Unread::default());

        // Away and back again with every picture read: nothing is asked.
        say(&link, session(PICTURE, false, address), cx);
        say(&link, session(PICTURE, true, address), cx);
        wait_a_minute(&page, &pictures, cx);
        assert_eq!(pictures.all(), 3);
    }

    #[gpui::test]
    fn a_picture_that_fails_again_is_asked_for_once_each_return(cx: &mut gpui::TestAppContext) {
        let (pictures, address) = Pictures::start();
        pictures.fail(&[PORTRAIT, BLURS]);
        let (page, link, cx) = open(session(PICTURE, false, address), cx);
        until(&page, cx, "asked for its pictures", |_| pictures.all() == 2);
        settle(&page, &pictures, cx);
        assert_eq!(
            page.read_with(cx, |page, _| page.unread),
            Unread {
                portrait: true,
                blurs: true
            }
        );

        // Back, but the pictures still fail: each is asked for once, and
        // not again however long the page waits.
        say(&link, session(PICTURE, true, address), cx);
        wait_a_minute(&page, &pictures, cx);
        assert_eq!(pictures.all(), 4);
        assert_eq!(
            page.read_with(cx, |page, _| page.unread),
            Unread {
                portrait: true,
                blurs: true
            }
        );

        // Away and back once more, and they are read.
        pictures.fail(&[]);
        say(&link, session(PICTURE, false, address), cx);
        say(&link, session(PICTURE, true, address), cx);
        wait_a_minute(&page, &pictures, cx);
        for size in [PORTRAIT, BLURS] {
            assert_eq!(pictures.asked(PICTURE, size), 3);
        }
        let shown = page.read_with(cx, |page, _| page.portrait.is_some());
        assert!(shown);
    }

    #[gpui::test]
    fn a_read_that_fails_after_the_hub_is_back_is_asked_for_again(cx: &mut gpui::TestAppContext) {
        let (pictures, address) = Pictures::start();
        // The portrait's read is under way as the hub comes back, and fails
        // after: it was asked of the hub that went.
        pictures.fail(&[PORTRAIT]);
        pictures.hold(&[PORTRAIT]);
        let (page, link, cx) = open(session(PICTURE, false, address), cx);
        until(&page, cx, "asked for its pictures", |page| {
            pictures.all() == 2 && page.pictures_in_flight == 1
        });
        say(&link, session(PICTURE, true, address), cx);
        cx.run_until_parked();
        pictures.fail(&[]);
        pictures.hold(&[]);
        until(&page, cx, "read its portrait", |page| {
            page.portrait.is_some()
        });
        settle(&page, &pictures, cx);
        assert_eq!(pictures.asked(PICTURE, PORTRAIT), 2);
        assert_eq!(pictures.all(), 3);
    }

    #[gpui::test]
    fn a_picture_the_server_has_none_of_is_not_asked_for_again(cx: &mut gpui::TestAppContext) {
        let (pictures, address) = Pictures::start();
        let (page, link, cx) = open(session(NONE, true, address), cx);
        until(&page, cx, "asked for its pictures", |_| pictures.all() == 2);
        settle(&page, &pictures, cx);
        assert_eq!(page.read_with(cx, |page, _| page.unread), Unread::default());
        for _ in 0..3 {
            say(&link, session(NONE, false, address), cx);
            say(&link, session(NONE, true, address), cx);
            wait_a_minute(&page, &pictures, cx);
        }
        assert_eq!(pictures.all(), 2);
    }

    #[gpui::test]
    fn leaving_during_initial_read_resumes_pictures_on_return(cx: &mut gpui::TestAppContext) {
        let (pictures, address) = Pictures::start();
        pictures.hold(&[PORTRAIT, BLURS]);
        let (page, _link, cx) = open(session(PICTURE, true, address), cx);
        until(&page, cx, "asked for its pictures", |page| {
            pictures.all() == 2 && page.pictures_in_flight == 2
        });

        // Navigate away while both header picture reads are still in flight.
        page.update(cx, |page, cx| page.seen(false, cx));
        until(&page, cx, "cancelled reads settled", |page| {
            page.pictures_in_flight == 0
        });
        assert_eq!(page.read_with(cx, |page, _| page.unread), Unread::default());
        assert!(!page.read_with(cx, |page, _| page.picture_failed));

        // Return to the same artist at the same scale: both reads resume.
        pictures.hold(&[]);
        page.update(cx, |page, cx| {
            page.seen(true, cx);
            cx.notify();
        });
        until(&page, cx, "pictures loaded after returning", |page| {
            page.portrait.is_some() && !page.stale_blurs
        });
        settle(&page, &pictures, cx);
        assert_eq!(pictures.asked(PICTURE, FACE), 0);
        assert_eq!(pictures.asked(PICTURE, PORTRAIT), 2);
        assert_eq!(pictures.asked(PICTURE, BLURS), 2);
    }

    #[gpui::test]
    fn shelf_cover_cache_evicts_scrolled_past_covers_to_stay_within_budget(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_pictures, address) = Pictures::start();
        let (page, _link, cx) = open(session(NONE, true, address), cx);
        let chunk = MAX_COVER_BYTES / 3;
        let make = || {
            Arc::new(RenderImage::new(vec![image::Frame::new(
                image::RgbaImage::new(1, 1),
            )]))
        };
        page.update(cx, |page, cx| {
            page.covers.set_sizes(&[60, 280, 440]);
            let now = Instant::now();
            for i in 1u8..=6 {
                page.covers.begin_frame();
                page.covers.begin_frame();
                let art = Id::from_bytes([i; 16]);
                let Some(generation) = page.covers.want(art, 280, now) else {
                    unreachable!()
                };
                let landed = page
                    .covers
                    .land(art, 280, generation, Ok((make(), chunk)), now);
                for old in landed.evicted {
                    crate::covers::drop_unshared(old, None, cx);
                }
            }
            assert!(
                page.covers.bytes() <= MAX_COVER_BYTES,
                "expected cover_bytes ({}) <= MAX_COVER_BYTES ({})",
                page.covers.bytes(),
                MAX_COVER_BYTES
            );
            assert!(page.covers.len() <= 3);
        });
    }

    #[test]
    fn unknown_library_change_is_taken_for_a_catalog_change() {
        assert!(catalog_changed(&[LibraryChange::parse("lyrics")]));
        assert!(catalog_changed(&[LibraryChange::Metadata]));
        assert!(!catalog_changed(&[
            LibraryChange::Stats,
            LibraryChange::Ratings,
            LibraryChange::Artwork
        ]));
    }

    fn section(index: u64, shelf: impl Into<Option<Shelf>>, label: &str) -> Section {
        Section {
            label: label.to_owned(),
            index,
            shelf: shelf.into(),
        }
    }

    #[test]
    fn album_on_unknown_shelf_is_shown_under_a_heading() {
        let (vinyl, tape) = (Shelf::parse("vinyl"), Shelf::parse("tape"));
        let sections = [
            section(0, Shelf::Albums, "LPs"),
            section(1, vinyl.clone(), "Vinyl"),
            section(2, tape.clone(), " "),
            section(3, None, "Other records"),
            section(4, None, ""),
        ];
        let albums: Vec<_> = (0..5).map(album).collect();
        let shelves = shelve(&albums, &sections);
        let shelved = |shelf: Option<&Shelf>, heading: &'static str, n| Shelved {
            shelf: shelf.cloned(),
            heading: heading.into(),
            records: vec![album(n)],
        };
        // A known shelf is headed in this app's words, and an unknown one,
        // or one the server names none for, in the server's, or "Other
        // records" when it gives none.
        let expected = [
            shelved(Some(&Shelf::Albums), "Albums", 0),
            shelved(Some(&vinyl), "Vinyl", 1),
            shelved(Some(&tape), "Other records", 2),
            shelved(None, "Other records", 3),
            shelved(None, "Other records", 4),
        ];
        assert_eq!(shelves, expected);
        let ids = [
            card_id(Some(&Shelf::Albums), 0, 0),
            card_id(Some(&vinyl), 1, 0),
            card_id(Some(&tape), 2, 0),
            card_id(None, 3, 0),
            card_id(None, 4, 0),
            card_id(Some(&Shelf::parse("3")), 5, 0),
        ];
        for (at, id) in ids.iter().enumerate() {
            assert!(!ids.iter().skip(at + 1).any(|other| other == id), "{id:?}");
        }
    }

    /// An invented album of theirs, the `n`th, with no cover.
    fn album(n: usize) -> AlbumTile {
        let mut id = [0xA0; 16];
        id[..8].copy_from_slice(&(n as u64).to_be_bytes());
        AlbumTile {
            play_count: None,
            album: ritornel_contract::AlbumRef::ReleaseGroup {
                id: Id::from_bytes(id).into(),
            },
            shown_release_id: None,
            title: Some(format!("Invented Album {n}")),
            artist_credit: None,
            year: Some(2000),
            track_count: 10,
            duration_ms: 0,
            version_count: 1,
            image_id: None,
            quality: None,
        }
    }

    /// Where each of `albums` has its cover with the page `width` points wide.
    fn covers_at(
        page: &Entity<Artist>,
        albums: &[AlbumTile],
        width: f32,
        cx: &mut gpui::VisualTestContext,
    ) -> Vec<gpui::Bounds<gpui::Pixels>> {
        // This draws the page.
        cx.simulate_resize(gpui::size(px(width), px(900.)));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            albums
                .iter()
                .map(|tile| {
                    let bounds = page.landings.bounds(tile.album.id());
                    assert!(bounds.is_some(), "no cover drawn at {width}");
                    bounds.unwrap_or_default()
                })
                .collect()
        })
    }

    #[gpui::test]
    fn a_shelf_fills_each_row_at_every_width(cx: &mut gpui::TestAppContext) {
        let (_pictures, address) = Pictures::start();
        let (page, _link, cx) = open(session(NONE, true, address), cx);
        until(&page, cx, "was read", |page| page.page.is_some());
        let step = FIRST_CARD + 20.;
        // Every width from 800 to 1,300 points, where the leftover room
        // between four to six albums seldom comes to whole pixels, and
        // the widest windows; one or three albums never fill a row.
        let every: Vec<f32> = (800..=1300)
            .chain([2000, 2600, 3400])
            .map(|width| width as f32)
            .collect();
        let few = vec![700., 1100., 2000., 3400.];
        for (count, widths) in [(1, &few), (3, &few), (9, &every), (20, &every)] {
            let albums: Vec<AlbumTile> = (0..count).map(album).collect();
            page.update(cx, |page, cx| {
                page.shelves = shelve(&albums, &[section(0, Shelf::Albums, "")]);
                page.measured_area = 0.;
                cx.notify();
            });
            for &width in widths {
                let covers = covers_at(&page, &albums, width, cx);
                // With no history beside them, the albums have the page's
                // whole measure.
                let wide = width - 2. * gutter(width);
                let top = covers.first().map(|at| at.origin.y);
                let columns = covers
                    .iter()
                    .take_while(|at| Some(at.origin.y) == top)
                    .count();
                // A row holds the exact number of albums that fit.
                let expected = (((wide + 20.) / step).floor() as usize).max(1).min(count);
                assert_eq!(
                    columns, expected,
                    "{count} albums at {width}: expected {expected} in the first row, got {columns}",
                );
                // Each row lies level, its albums under the first row's.
                let first: Vec<_> = covers.iter().take(columns).map(|at| at.origin.x).collect();
                for (at, row) in covers.chunks(columns).enumerate() {
                    let xs: Vec<_> = row.iter().map(|cover| cover.origin.x).collect();
                    assert_eq!(
                        xs,
                        first.get(..row.len()).unwrap_or_default(),
                        "{count} albums at {width}: row {at} out of the columns",
                    );
                    let level = row.first().map(|cover| cover.origin.y);
                    assert!(
                        row.iter().all(|cover| Some(cover.origin.y) == level),
                        "{count} albums at {width}: row {at} not level",
                    );
                }
                // Albums that leave room over sit at their natural spacing.
                if let [one, two, ..] = covers.as_slice()
                    && count as f32 * step - 20. <= wide
                {
                    let spacing = f32::from(two.origin.x - one.origin.x);
                    assert_eq!(spacing, step, "{count} albums at {width}");
                }
            }
        }
    }

    #[gpui::test]
    fn an_artist_that_could_not_be_read_says_so_and_tries_again(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub};

        // Every answer is a receipt, which is no artist.
        let (net, asked) = hub(Vec::new(), Answers::default());
        let (page, _link, cx) = open(net, cx);
        let failed = |page: &Artist| {
            page.problem
                .as_ref()
                .is_some_and(|problem| !problem.retrying)
        };
        until(&page, cx, "said it could not be read", failed);
        assert!(page.read_with(cx, |page, _| page.ready()));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let button = cx.debug_bounds("try-again");
        assert!(button.is_some() && cx.debug_bounds("notice").is_some());
        cx.simulate_click(button.unwrap_or_default().center(), gpui::Modifiers::none());
        until(&page, cx, "read it again and failed", |page| {
            asked.of("artists.get").len() == 2 && failed(page)
        });
        let during = page.update(cx, |page, cx| {
            page.read(false, cx);
            page.problem.as_ref().map(|problem| problem.retrying)
        });
        assert_eq!(during, Some(true));

        // Read at last, the notice goes.
        page.update(cx, |page, cx| {
            page.reading = None;
            page.took(
                Read {
                    artist: None,
                    shelves: None,
                    revision: 1,
                    songs: Vec::new(),
                    songs_revision: Some(1),
                    catalog_revision: Some(1),
                    history: None,
                },
                cx,
            );
            assert!(page.problem.is_none());
        });
    }

    #[gpui::test]
    fn artist_plays_only_stamps_loose_revision_and_keeps_oldest_watermark(
        cx: &mut gpui::TestAppContext,
    ) {
        use serde_json::json;

        let (send, mut calls) = tokio::sync::mpsc::channel::<String>(64);
        let (answer, receive) = tokio::sync::mpsc::channel(64);
        let _runtime = crate::net::rt().enter();
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let tracks_rev = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let history_rev = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let tr = Arc::clone(&tracks_rev);
        let hr = Arc::clone(&history_rev);
        crate::net::rt().spawn(async move {
            while let Some(text) = calls.recv().await {
                let Ok(ritornel_contract::Frame::Request(request)) =
                    ritornel_contract::Frame::decode(&text)
                else {
                    continue;
                };
                let outcome = match request.method.as_str() {
                    "artists.get" => Ok(json!({
                        "artistId": ArtistId::from(ARTIST),
                        "name": "Invented Artist",
                        "sortName": null,
                        "albumCount": 0,
                        "trackCount": 0,
                        "imageId": null,
                        "portrait": false,
                        "dominantColor": null,
                        "libraryRevision": 1,
                        "catalogRevision": 1,
                    })),
                    "albums.list" => Ok(json!({
                        "total": 0, "offset": 0, "catalogRevision": 1, "libraryRevision": 1,
                        "items": [], "sections": [],
                    })),
                    "tracks.list" => Ok(json!({
                        "total": 0, "offset": 0, "catalogRevision": 4,
                        "libraryRevision": tr.load(std::sync::atomic::Ordering::Relaxed),
                        "items": [],
                    })),
                    "history.artist" => Ok(json!({
                        "plays": 0, "lastYear": 0, "years": [], "records": [], "sentence": [],
                        "libraryRevision": hr.load(std::sync::atomic::Ordering::Relaxed),
                    })),
                    _ => Err(ritornel_contract::RpcError::new(
                        ritornel_contract::ErrorCode::Unsupported,
                        "not in this test",
                    )),
                };
                let frame = ritornel_contract::Frame::Response(ritornel_contract::Response {
                    id: Some(request.id),
                    outcome,
                });
                if answer.send(frame.encode()).await.is_err() {
                    return;
                }
            }
        });
        let (_pictures, address) = Pictures::start();
        let net = Net::satellite(client, Default::default()).with_art(address, SIZES.to_vec());
        let (page, _link, cx) = open(net, cx);
        until(&page, cx, "initial load settled", |page| {
            page.page.is_some()
        });

        tracks_rev.store(10, std::sync::atomic::Ordering::Relaxed);
        history_rev.store(12, std::sync::atomic::Ordering::Relaxed);
        page.update(cx, |page, cx| {
            page.whole_wanted = false;
            page.read(true, cx);
        });
        until(&page, cx, "plays-only refresh completed", |page| {
            page.revision == 10
        });
        page.read_with(cx, |page, cx| {
            assert_eq!(
                page.revision, 10,
                "oldest revision across loose (10) & history (12)"
            );
            assert_eq!(page.catalog_revision, 1);
            assert_eq!(page.tracks.read(cx).revision(), 10);
        });
    }

    #[gpui::test]
    fn hub_restore_resets_revisions_and_accepts_lower_change(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::LibraryEvent;
        use std::sync::atomic::AtomicU64;

        let (send, mut calls) = tokio::sync::mpsc::channel::<String>(64);
        let (answer, receive) = tokio::sync::mpsc::channel(64);
        let _runtime = crate::net::rt().enter();
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let rev = Arc::new(AtomicU64::new(50));
        let asked_artist = Arc::new(AtomicUsize::new(0));
        let rev_task = Arc::clone(&rev);
        let asked_task = Arc::clone(&asked_artist);
        crate::net::rt().spawn(async move {
            while let Some(text) = calls.recv().await {
                let Ok(ritornel_contract::Frame::Request(request)) =
                    ritornel_contract::Frame::decode(&text)
                else {
                    continue;
                };
                let r = rev_task.load(Ordering::SeqCst);
                let outcome = match request.method.as_str() {
                    "artists.get" => {
                        asked_task.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({
                            "artistId": ArtistId::from(ARTIST),
                            "name": format!("Artist v{r}"),
                            "sortName": null,
                            "albumCount": 0,
                            "trackCount": 0,
                            "imageId": null,
                            "portrait": false,
                            "dominantColor": null,
                            "libraryRevision": r,
                            "catalogRevision": r,
                        }))
                    }
                    "albums.list" => Ok(json!({
                        "total": 0, "offset": 0, "catalogRevision": r, "libraryRevision": r,
                        "items": [], "sections": [],
                    })),
                    "tracks.list" => Ok(json!({
                        "total": 0, "offset": 0, "catalogRevision": r, "libraryRevision": r,
                        "items": [],
                    })),
                    "history.artist" => Ok(json!({
                        "plays": r, "lastYear": 0, "years": [], "records": [], "sentence": [],
                        "libraryRevision": r,
                    })),
                    _ => Err(ritornel_contract::RpcError::new(
                        ritornel_contract::ErrorCode::Unsupported,
                        "not in this test",
                    )),
                };
                let frame = ritornel_contract::Frame::Response(ritornel_contract::Response {
                    id: Some(request.id),
                    outcome,
                });
                if answer.send(frame.encode()).await.is_err() {
                    return;
                }
            }
        });
        let (_pictures, address) = Pictures::start();
        let net = Net::satellite(Arc::clone(&client), true).with_art(address, SIZES.to_vec());
        let (page, link, cx) = open(net, cx);
        until(&page, cx, "loaded at revision 50", |page| {
            page.revision == 50 && page.catalog_revision == 50
        });

        // Hub goes away, restores to 10, and comes back in the same local session.
        rev.store(10, Ordering::SeqCst);
        say(
            &link,
            Net::satellite(Arc::clone(&client), false).with_art(address, SIZES.to_vec()),
            cx,
        );
        say(
            &link,
            Net::satellite(Arc::clone(&client), true).with_art(address, SIZES.to_vec()),
            cx,
        );
        until(&page, cx, "re-read restored revision 10", |page| {
            asked_artist.load(Ordering::SeqCst) == 2 && page.name.as_ref() == "Artist v10"
        });
        page.read_with(cx, |page, _| {
            assert_eq!(page.revision, 10, "hub return must reset library revision");
            assert_eq!(
                page.catalog_revision, 10,
                "hub return must reset catalog revision"
            );
        });

        // Next change at revision 11 must be accepted.
        rev.store(11, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 11,
                catalog_revision: 11,
                changed: vec![LibraryChange::Metadata],
            })));
        });
        until(&page, cx, "accepted revision 11 after restore", |page| {
            asked_artist.load(Ordering::SeqCst) == 3
                && page.revision == 11
                && page.catalog_revision == 11
                && page.name.as_ref() == "Artist v11"
        });

        // Local reconnect after restore also resets revisions and accepts 11.
        page.update(cx, |page, _| {
            page.revision = 50;
            page.catalog_revision = 50;
        });
        rev.store(10, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Away);
            cx.emit(LinkEvent::Connected(Arc::new(
                Net::satellite(Arc::clone(&client), true).with_art(address, SIZES.to_vec()),
            )));
        });
        until(
            &page,
            cx,
            "re-read revision 10 on local reconnect",
            |page| {
                asked_artist.load(Ordering::SeqCst) == 4
                    && page.revision == 10
                    && page.catalog_revision == 10
                    && page.name.as_ref() == "Artist v10"
            },
        );
        rev.store(11, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 11,
                catalog_revision: 11,
                changed: vec![LibraryChange::Stats],
            })));
        });
        until(
            &page,
            cx,
            "accepted revision 11 after local reconnect",
            |page| page.revision == 11,
        );
    }

    fn artist_read_answers(rev: u64, name: &str) -> crate::places::tests::Answers {
        let answers = crate::places::tests::Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                (
                    "artists.get".into(),
                    Ok(json!({
                        "artistId": ArtistId::from(ARTIST),
                        "name": name,
                        "sortName": null,
                        "albumCount": 0,
                        "trackCount": 0,
                        "imageId": null,
                        "portrait": false,
                        "dominantColor": null,
                        "libraryRevision": rev,
                        "catalogRevision": rev,
                    })),
                ),
                (
                    "albums.list".into(),
                    Ok(json!({
                        "total": 0, "offset": 0, "catalogRevision": rev, "libraryRevision": rev,
                        "items": [], "sections": [],
                    })),
                ),
                (
                    "tracks.list".into(),
                    Ok(json!({
                        "total": 0, "offset": 0, "catalogRevision": rev, "libraryRevision": rev,
                        "items": [],
                    })),
                ),
                (
                    "history.artist".into(),
                    Ok(json!({
                        "plays": rev, "lastYear": 0, "years": [], "records": [], "sentence": [],
                        "libraryRevision": rev,
                    })),
                ),
            ]);
        answers
    }

    #[gpui::test]
    fn late_read_after_reconnect_and_hub_return_while_behind_is_ignored(
        cx: &mut gpui::TestAppContext,
    ) {
        let gate = crate::places::tests::Gate::on("artists.get", 0);
        let (client, asked) =
            crate::places::tests::scripted(artist_read_answers(50, "Stale v50"), Some(&gate));
        let (_pictures, address) = Pictures::start();
        let net = Net::satellite(Arc::clone(&client), true).with_art(address, SIZES.to_vec());
        let (page, link, cx) = open(net, cx);
        until(&page, cx, "old read started", |_| {
            asked.of("artists.get").len() == 1
        });

        // Move the page behind another, then reconnect to a new session while
        // the old read is still in flight.
        page.update(cx, |page, cx| page.seen(false, cx));
        let hub_answers = artist_read_answers(60, "Stale Pre-Restore");
        let hub_gate = crate::places::tests::Gate::on("artists.get", 0);
        let (client2, asked2) = crate::places::tests::scripted(hub_answers, Some(&hub_gate));
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(
                Net::satellite(Arc::clone(&client2), true).with_art(address, SIZES.to_vec()),
            )));
        });
        gate.release_and_flush(&client, cx);
        page.read_with(cx, |page, _| {
            assert_eq!(
                page.revision, 0,
                "late old-session read must not stamp revision 50 after reconnect"
            );
            assert_eq!(
                page.catalog_revision, 0,
                "late old-session read must not stamp catalog_revision 50 after reconnect"
            );
        });

        // Show the page so a new read begins on `client2`, hide it again, then
        // drop and return the hub within the same session while that read is held.
        page.update(cx, |page, cx| page.seen(true, cx));
        until(&page, cx, "hub read started", |_| {
            asked2.of("artists.get").len() == 1
        });
        page.update(cx, |page, cx| page.seen(false, cx));
        say(
            &link,
            Net::satellite(Arc::clone(&client2), false).with_art(address, SIZES.to_vec()),
            cx,
        );
        say(
            &link,
            Net::satellite(Arc::clone(&client2), true).with_art(address, SIZES.to_vec()),
            cx,
        );
        hub_gate.release_and_flush(&client2, cx);
        page.read_with(cx, |page, _| {
            assert_eq!(
                page.revision, 0,
                "late pre-restore read must not stamp revision 60 after hub return"
            );
            assert_eq!(
                page.catalog_revision, 0,
                "late pre-restore read must not stamp catalog_revision 60 after hub return"
            );
        });
    }

    fn picture_answers(pages: &[(Option<Id>, Option<Id>)]) -> crate::places::tests::Answers {
        let answers = crate::places::tests::Answers::default();
        for (index, &(portrait, header)) in pages.iter().enumerate() {
            let next = artist_read_answers(index as u64 + 1, "Ink");
            let mut next = lock(&next);
            for (method, answer) in next.iter_mut() {
                if method == "artists.get"
                    && let Ok(page) = answer
                {
                    let Some(page) = page.as_object_mut() else {
                        unreachable!()
                    };
                    if let Some(id) = portrait {
                        page.insert("imageId".into(), json!(ImageId::from(id)));
                        page.insert("portrait".into(), json!(true));
                        page.insert(
                            "portraitSource".into(),
                            json!({
                                "source":"commons", "credit":"A. Ink · CC BY",
                                "creditUrl":"https://example.org/face"
                            }),
                        );
                    }
                    if let Some(id) = header {
                        page.insert("headerImageId".into(), json!(ImageId::from(id)));
                        page.insert(
                            "headerSource".into(),
                            json!({
                                "source":"discogs", "credit":"Discogs",
                                "creditUrl":"http://example.org/band"
                            }),
                        );
                    }
                }
            }
            lock(&answers).append(&mut next);
        }
        answers
    }

    fn changed(link: &Entity<Link>, revision: u64, cx: &mut gpui::VisualTestContext) {
        link.update(cx, |l, cx| {
            l.forward(
                Event::Library(ritornel_contract::LibraryEvent {
                    library_revision: revision,
                    catalog_revision: 1,
                    changed: vec![LibraryChange::Artwork],
                }),
                cx,
            );
        });
    }

    #[gpui::test]
    fn artwork_burst_shares_one_follow_up(cx: &mut gpui::TestAppContext) {
        let gate = crate::places::tests::Gate::on("artists.get", 0);
        let answers = artist_read_answers(1, "First");
        lock(&answers).append(&mut lock(&artist_read_answers(4, "Last")));
        let (client, asked) = crate::places::tests::scripted(answers, Some(&gate));
        let (page, link, cx) = open(Net::satellite(client.clone(), true), cx);
        until(&page, cx, "started the read", |_| {
            !asked.of("artists.get").is_empty()
        });
        for revision in 2..=4 {
            changed(&link, revision, cx);
        }
        gate.release_and_flush(&client, cx);
        until(&page, cx, "finished the follow-up", |p| p.reading.is_none());
        assert_eq!(page.read_with(cx, |p, _| p.revision), 4);
        assert_eq!(asked.of("artists.get").len(), 2);
        assert_eq!(asked.of("albums.list").len(), 2);
    }

    #[gpui::test]
    fn other_name_is_kept_separate_by_one_press(cx: &mut gpui::TestAppContext) {
        let ids = [ARTIST, NONE].map(ArtistId::from);
        let answers = artist_read_answers(1, "The Moss Trio");
        for (method, answer) in lock(&answers).iter_mut() {
            if let ("artists.get", Ok(page)) = (method.as_str(), answer) {
                page["alsoTaggedAs"] = json!([{"artistId": ids[1], "name": "Moss Trio"}]);
            }
        }
        let (net, asked) = crate::places::tests::hub(Vec::new(), answers);
        let (page, _, cx) = open(net, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(850.)));
        until(&page, cx, "read the artist", |page| page.page.is_some());
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("also-tagged-as").is_some());
        let control = cx.debug_bounds("keep-separate-0").unwrap_or_default();
        cx.simulate_click(control.center(), gpui::Modifiers::none());
        until(&page, cx, "sent the answer", |_| {
            !asked.of("curation.apply").is_empty()
        });
        let sent = asked.of("curation.apply").remove(0);
        assert_eq!(sent.get("type"), Some(&json!("keep_apart")));
        assert_eq!(sent.get("artistIds"), Some(&json!(ids)));
    }

    #[gpui::test]
    fn artist_header_tracks_the_open_page(cx: &mut gpui::TestAppContext) {
        let answers = picture_answers(&[
            (Some(PICTURE), None),
            (Some(PICTURE), Some(HEADER)),
            (None, Some(HEADER)),
            (None, None),
        ]);
        let (client, calls) = crate::places::tests::scripted(answers, None);
        let (pictures, address) = Pictures::start();
        let sizes = ritornel_contract::IMAGE_SIZES.to_vec();
        let net = Net::satellite(client, true).with_art(address, sizes);
        let (page, link, cx) = open(net, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(850.)));
        until(&page, cx, "made the portrait", |p| p.ready());
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("banner-blur").is_some());
        assert!(cx.debug_bounds("banner-portrait").is_some());
        assert!(cx.debug_bounds("artist-header").is_none());
        assert!(cx.debug_bounds("header-credit").is_none());

        changed(&link, 2, cx);
        until(&page, cx, "made the wide header", |p| {
            p.header.contains(HEADER, 2048) && p.melted.as_ref().is_some_and(|m| m.0.round)
        });
        assert!(cx.refresh().is_ok());
        assert_eq!(pictures.asked(HEADER, 2048), 1);
        let image = page.read_with(cx, |p, _| p.header.get_any(HEADER));
        let size = image.unwrap_or_else(|| unreachable!()).size(0);
        assert_eq!(size.width.0, 3 * size.height.0);
        let banner = cx.debug_bounds("banner").unwrap_or_default();
        assert_eq!(cx.debug_bounds("artist-header"), Some(banner));
        assert!(cx.debug_bounds("banner-blur").is_none());
        assert!(cx.debug_bounds("banner-portrait").is_some());
        page.update(cx, |page, cx| {
            page.shelves = shelve(&[album(0)], &[section(0, Shelf::Albums, "Albums")]);
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        let records = cx
            .debug_bounds("artist-records")
            .unwrap_or_else(|| unreachable!());
        assert_eq!(records.top(), px(banner::HEIGHT + banner::BELOW));
        assert!(records.size.height > px(FIRST_CARD));
        let footer = cx
            .debug_bounds("artist-credits")
            .unwrap_or_else(|| unreachable!());
        assert!(footer.top() >= records.bottom() + px(28.));
        let mut left = footer.left();
        for (id, url) in [
            ("portrait-credit", "https://example.org/face"),
            ("header-credit", "http://example.org/band"),
        ] {
            let line = cx
                .debug_bounds(id)
                .unwrap_or_else(|| unreachable!("missing {id}"));
            assert!(line.top() >= footer.top() && line.left() >= left);
            left = line.right();
            cx.simulate_click(line.center(), gpui::Modifiers::none());
            assert_eq!(cx.opened_url().as_deref(), Some(url));
        }

        changed(&link, 3, cx);
        until(&page, cx, "removed the portrait", |p| p.revision == 3);
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("banner-portrait").is_none());
        assert!(cx.debug_bounds("portrait-credit").is_none());
        assert!(cx.debug_bounds("artist-header").is_some());
        assert!(cx.debug_bounds("header-credit").is_some());
        assert_eq!(pictures.asked(HEADER, 2048), 1);

        changed(&link, 4, cx);
        until(&page, cx, "removed the header", |p| p.revision == 4);
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("banner-portrait").is_none());
        assert!(cx.debug_bounds("artist-header").is_none());
        assert!(cx.debug_bounds("header-credit").is_none());
        assert!(cx.debug_bounds("banner-blur").is_some());
        assert_eq!(calls.of("artists.get").len(), 4);
    }

    #[gpui::test]
    fn app_level_sources_leave_no_artist_footer(cx: &mut gpui::TestAppContext) {
        let answers = picture_answers(&[(Some(PICTURE), Some(HEADER))]);
        for (method, result) in lock(&answers).iter_mut() {
            if method == "artists.get"
                && let Ok(page) = result
            {
                page["portraitSource"] = json!({"source": "fanarttv"});
                page["headerSource"] = json!({"source": "theaudiodb"});
            }
        }
        let (client, _) = crate::places::tests::scripted(answers, None);
        let (_pictures, address) = Pictures::start();
        let net = Net::satellite(client, true).with_art(address, SIZES.to_vec());
        let (page, _link, cx) = open(net, cx);
        until(&page, cx, "read both sources", |p| p.page.is_some());
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("artist-records").is_some());
        for id in ["artist-credits", "portrait-credit", "header-credit"] {
            assert!(cx.debug_bounds(id).is_none(), "unexpected {id}");
        }
    }

    #[gpui::test]
    fn missing_header_keeps_the_blended_portrait(cx: &mut gpui::TestAppContext) {
        let answers = picture_answers(&[(Some(PICTURE), Some(NONE))]);
        let (client, _) = crate::places::tests::scripted(answers, None);
        let (pictures, address) = Pictures::start();
        let sizes = ritornel_contract::IMAGE_SIZES.to_vec();
        let net = Net::satellite(client, true).with_art(address, sizes);
        let (page, _, cx) = open(net, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(850.)));
        until(&page, cx, "settled the missing header", |p| {
            pictures.asked(NONE, 2048) > 0 && !p.header.has_in_flight() && p.ready()
        });
        page.read_with(cx, |p, _| {
            assert!(p.melted.as_ref().is_some_and(|m| !m.0.round));
            assert_eq!(p.portrait_bucket(2.), 1024);
        });
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("banner-blur").is_some());
    }

    #[gpui::test]
    fn artwork_retries_both_missing_pictures(cx: &mut gpui::TestAppContext) {
        let answers = picture_answers(&[(Some(NONE), Some(NONE)); 2]);
        let (client, _) = crate::places::tests::scripted(answers, None);
        let (pictures, address) = Pictures::start();
        let net = Net::satellite(client, true).with_art(address, SIZES.to_vec());
        let (page, link, cx) = open(net, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(850.)));
        for revision in [1, 2] {
            if revision == 2 {
                changed(&link, revision, cx);
            }
            until(&page, cx, "settled both 404s", |p| {
                p.revision == revision
                    && p.picture_failed
                    && p.missing_blur
                    && !p.header.has_in_flight()
                    && p.pictures_in_flight == 0
                    && pictures.all() >= 3 * revision as usize
            });
            assert!(cx.refresh().is_ok());
            assert_eq!(pictures.asked(NONE, 1024), 2 * revision as usize);
            assert_eq!(pictures.asked(NONE, BLURS), revision as usize);
            assert!(cx.debug_bounds("banner-portrait").is_none());
            assert!(cx.debug_bounds("artist-header").is_none());
        }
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
                    if heard.of("artists.get").len() == 1 {
                        drop_task.notified().await;
                        return;
                    }
                }
            }
        });
        let (_pictures, address) = Pictures::start();
        let net = Net::satellite(client, true).with_art(address, SIZES.to_vec());
        let (page, link, cx) = open(net, cx);
        until(&page, cx, "first read started", |_| {
            asked.of("artists.get").len() == 1
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        drop_conn.notify_one();
        until(&page, cx, "first read failure recorded problem", |page| {
            page.problem.is_some() && page.ready()
        });
    }
}

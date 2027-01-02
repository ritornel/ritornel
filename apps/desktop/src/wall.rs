//! The Library collections ("Library walls and cover loading" in
//! docs/internals/desktop.md).
//!
//! The wall keeps its own scroll position and draws only the lines of
//! tiles or songs in view, from scratch each frame (`layout.rs`). Rows are read a
//! page of 100 at a time via stateless `artists.list`, `albums.list` or `tracks.list`
//! calls; covers come through `covers.rs`.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use gpui::{
    AnyElement, Bounds, Context, EventEmitter, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, Render, ScrollEvent, SharedString,
    StatefulInteractiveElement, Styled, TouchPhase, Window, canvas, div, linear_color_stop,
    linear_gradient, point, prelude::FluentBuilder, px, size,
};
use ritornel_contract::ErrorReason;
use ritornel_contract::methods::{
    AlbumsList, AlbumsLocate, ArtistsList, ArtistsLocate, Method, TracksList, TracksLocate,
};
use ritornel_contract::{
    AlbumLocateTarget, AlbumRef, AlbumsLocateParams, ArtistLocateTarget, ArtistRow,
    ArtistsLocateParams, FILTER_VERSION, Filter, Id, ListParams, Located, Predicate, RecordType,
    ServerRole, SortKey, TrackId, TrackLocateTarget, TrackRow, TracksLocateParams,
};
use ritornel_ui::InteractiveExt as _;
use tokio::sync::watch;
use unicode_normalization::char::is_combining_mark;
use unicode_segmentation::UnicodeSegmentation;

mod filters;
mod songs;
pub(crate) use filters::Rule;
use filters::{Counts, Rules};

use crate::blank::Blank;
use crate::covers::{self, Cache, LoaderCounts, Wants};
use crate::find::{Cut, cut};
use crate::layout::{self, Layout, Shape, Style};
use crate::library_header::{
    COLLAPSE, DISPLAY_FONT, HEADER, Header, HeaderMenu, STRIP, header_height,
};
use crate::link::{Link, LinkEvent, State, Why};
use crate::measure::{Fling, Stats};
use crate::motion::Motion;
use crate::net::Net;
use crate::theme;
use crate::words;

/// Whether `key_char` text can start or extend the wall's type-to-jump prefix.
fn accepts_typed_text(typed: &str, text: &str) -> bool {
    if text == " " {
        return !typed.is_empty();
    }
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_first = first.is_alphanumeric() || (!typed.is_empty() && is_combining_mark(first));
    valid_first && chars.all(|c| c.is_alphanumeric() || is_combining_mark(c) || c == ' ')
}

/// Transient overlay ID for the Wall A–Z letter jump panel.
const WALL_INDEX_ID: &str = "wall-index";
const FOOT: f32 = 48.;
const LIST_GAP: f32 = 12.;
const NAME_SIZE: f32 = 16.;
const PAGE: usize = 100;
/// Pages of rows kept in memory (20,000 rows).
const KEEP_PAGES: usize = 200;
const PAGES_IN_FLIGHT: usize = 4;
const FAR_PAGES_IN_FLIGHT: usize = 2;
/// How often to restart a refresh when its visible pages disagree.
const PAGE_RETRIES: u8 = 2;
/// After a read fails, nothing more is read for this long, doubled with each
/// failure in a row up to `RETRY_MOST`: a server that answers every read with
/// an error is asked a few times a minute, not once a frame.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MOST: Duration = Duration::from_secs(30);

/// Decoded covers kept, in bytes of pixels. GPUI's sprite atlas holds a
/// second copy of each on the GPU. `RITORNEL_GPUI_COVER_MB` overrides it,
/// for measuring.
fn cover_budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        std::env::var("RITORNEL_GPUI_COVER_MB")
            .ok()
            .and_then(|mb| mb.parse::<usize>().ok())
            .unwrap_or(96)
            * 1024
            * 1024
    })
}

/// The tile selected: its row's ID, subject, index, epoch, and catalog revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selected {
    pub id: Id,
    pub subject: Subject,
    pub index: usize,
    pub epoch: u64,
    pub revision: u64,
}

/// How long after a key the next continues the name.
const TYPING: Duration = Duration::from_millis(1000);

/// The row a refresh keeps where it was on screen: its index in the list
/// last installed, what it is of, and how far below the wall's top it was.
/// Unsettled, its index is from before the refresh: it is not drawn, only
/// looked for again by the next.
#[derive(Debug, Clone, Copy)]
struct Anchor {
    index: usize,
    subject: Subject,
    screen: f32,
    settled: bool,
}

/// Where a refresh found its anchor's subject in the list it read.
#[derive(Debug, Clone, Copy)]
enum Relocated {
    Found(u64),
    /// Not in the list, or no subject to look for.
    Gone,
    /// Found in another revision than the list's: looked for again.
    Unsettled,
}

/// Distinguishes visits captured from one `Wall` instance from those restored
/// into a freshly created `Wall` after the main window is closed and reopened.
static NEXT_WALL_ID: AtomicU64 = AtomicU64::new(1);

/// The wall shares a loader and a cache across visits. Keep only enough
/// to reproduce the view, even when its rows have moved since this visit.
#[derive(Clone, Debug)]
pub(crate) struct Visit {
    wall_id: u64,
    serial: u64,
    pub kind: WallKind,
    style: Style,
    pub rules: Rules,
    filters_open: bool,
    order: Order,
    top: f32,
    anchor: Option<Anchor>,
    selected: Option<Selected>,
    reveal: Option<Id>,
    pending_jump: bool,
    epoch: u64,
}

impl Visit {
    pub(crate) fn all_artists(&self) -> bool {
        self.kind == WallKind::Artists && self.rules.active().next().is_none()
    }

    pub(crate) fn same_view(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.order == other.order
            && self.rules.active().eq(other.rules.active())
            && self.style == other.style
    }
}

/// A choice returns the keys to the wall, even if the item was already checked.
pub(crate) enum Choice {
    Collection(WallKind),
    Display(Style),
    Order(Order),
    Filter(Option<Rule>),
    Focus,
}
impl EventEmitter<Choice> for Wall {}

/// Stable identity of a tile or song, independent of its position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Subject {
    Album(AlbumRef),
    Artist(Id),
    Song(TrackId),
}

/// Which wall the Library shows ("Library walls and cover loading" in
/// docs/internals/desktop.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WallKind {
    Artists,
    Albums,
    Songs,
}

impl WallKind {
    const ALL: [Self; 3] = [Self::Artists, Self::Albums, Self::Songs];

    pub(crate) fn styles(self) -> &'static [Style] {
        use Style::*;
        if self == Self::Songs {
            &[List, CompactList]
        } else {
            &[Grid, CompactGrid, List, CompactList]
        }
    }
    fn saved_style(self, preferences: &crate::remember::Remembered) -> Style {
        self.styles()
            .iter()
            .copied()
            .find(|s| {
                preferences
                    .layouts
                    .get(self.name())
                    .is_some_and(|id| id == s.id())
            })
            .unwrap_or(if self == Self::Songs {
                Style::List
            } else {
                Style::Grid
            })
    }

    fn orders(self) -> &'static [Order] {
        match self {
            Self::Artists => &[BY_NAME, BY_PLAYS],
            Self::Albums => ALBUM_ORDERS,
            Self::Songs => SONG_ORDERS,
        }
    }

    fn default_order(self) -> Order {
        self.orders().first().cloned().unwrap_or(BY_NAME)
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Artists => "Artists",
            Self::Albums => "Albums",
            Self::Songs => "Songs",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Artists => "artists",
            Self::Albums => "albums",
            Self::Songs => "songs",
        }
    }

    /// A count of it: "1 album", "8,653 albums".
    fn count(self, total: usize) -> String {
        words::plural(
            total as u64,
            match self {
                Self::Artists => "artist",
                Self::Albums => "album",
                Self::Songs => "song",
            },
        )
    }
}

/// An order of a wall: its key, its name in the menu, and whether it is
/// laid out under headings of time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Order {
    pub key: SortKey,
    pub label: &'static str,
    pub dated: bool,
    /// What the remembered choice calls it.
    pub id: &'static str,
}

/// Artists opens by name for type-to-find. A visit keeps its chosen order.
const BY_NAME: Order = Order {
    key: SortKey::Name,
    label: "By name",
    dated: false,
    id: "name",
};
const BY_ARTIST: Order = Order {
    key: SortKey::Artist,
    label: "By artist",
    dated: false,
    id: "artist",
};
const BY_TITLE: Order = Order {
    key: SortKey::Title,
    label: "By title",
    dated: false,
    id: "title",
};
const BY_PLAYS: Order = Order {
    key: SortKey::Plays,
    label: "By plays",
    dated: false,
    id: "plays",
};
const SONG_ORDERS: &[Order] = &[
    BY_TITLE,
    Order {
        key: SortKey::Album,
        label: "By album",
        dated: false,
        id: "album",
    },
    BY_PLAYS,
];
const ALBUM_ORDERS: &[Order] = &[
    BY_ARTIST,
    BY_PLAYS,
    BY_TITLE,
    Order {
        key: SortKey::Year,
        label: "By year",
        dated: true,
        id: "year",
    },
    Order {
        key: SortKey::Added,
        label: "By date added",
        dated: true,
        id: "added",
    },
];

/// An order by the name the remembered choice gives it.
#[cfg(any(test, feature = "dev-tools"))]
pub(crate) fn order_named(id: &str) -> Option<Order> {
    ALBUM_ORDERS
        .iter()
        .chain(SONG_ORDERS)
        .chain([&BY_NAME])
        .find(|order| order.id == id)
        .cloned()
}

fn remembered_order(kind: WallKind, remembered: &crate::remember::Remembered) -> Order {
    let sort = match kind {
        WallKind::Artists => return BY_NAME,
        WallKind::Albums => &remembered.albums_sort,
        WallKind::Songs => &remembered.songs_sort,
    };
    saved_order(kind, sort)
}

fn saved_order(kind: WallKind, sort: &str) -> Order {
    kind.orders()
        .iter()
        .find(|order| order.id == sort)
        .cloned()
        .unwrap_or_else(|| kind.default_order())
}

pub(crate) struct TileRow {
    pub subject: Subject,
    /// The copy picked by a Match filter. Selection and returning artwork use the group.
    pub shown_release_id: Option<ritornel_contract::ReleaseId>,
    /// The ID a selection names it by.
    pub id: Id,
    pub title: SharedString,
    /// The line under the title: the artist, or how many albums.
    pub artist: SharedString,
    /// The names type-to-find matches: an artist's name and the one they
    /// are filed under; a record's artist and its title.
    pub names: (Option<String>, Option<String>),
    /// An artist with no picture shows the first letter of their name.
    pub initial: SharedString,
    pub round: bool,
    pub art: Option<Id>,
    pub soft: (Hsla, Hsla),
    /// For a record with no cover: the name its soft colour is made from.
    pub no_cover: Option<String>,
    /// A record's artist, the first its credit names: where Go to Artist goes.
    pub artist_id: Option<Id>,
    /// A record's release year, for type-to-find in Year order.
    pub year: Option<i64>,
    pub plays: Option<u64>,
}

impl TileRow {
    pub(crate) fn destination(&self) -> Subject {
        match self.shown_release_id {
            Some(id) => Subject::Album(AlbumRef::Release { id }),
            None => self.subject,
        }
    }

    /// A record as a wall's tile has it: what a page it opens is made from.
    pub(crate) fn of_album(tile: ritornel_contract::AlbumTile) -> Self {
        let title = tile.title.unwrap_or_else(|| "Untitled".to_owned());
        let artist_id = tile
            .artist_credit
            .as_ref()
            .and_then(|credit| credit.artist_ids.first().copied());
        let artist = tile
            .artist_credit
            .map_or_else(|| "Unknown artist".to_owned(), |credit| credit.text);
        let name = format!("{title}{artist}");
        let soft = theme::soft(&name);
        let no_cover = tile.image_id.is_none().then(|| name.clone());
        Self {
            subject: Subject::Album(tile.album),
            shown_release_id: None,
            id: tile.album.id(),
            names: (Some(artist.clone()), Some(title.clone())),
            initial: SharedString::default(),
            round: false,
            title: title.into(),
            artist: artist.into(),
            art: tile.image_id.map(Into::into),
            soft,
            no_cover,
            artist_id: artist_id.map(Into::into),
            year: tile.year,
            plays: tile.play_count,
        }
    }
}

#[derive(Clone)]
enum Row {
    Tile(Arc<TileRow>),
    Song(Arc<TrackRow>),
}

impl Row {
    fn subject(&self) -> Subject {
        match self {
            Self::Tile(t) => t.subject,
            Self::Song(s) => Subject::Song(s.track_id),
        }
    }

    fn id(&self) -> Id {
        match self {
            Self::Tile(t) => t.id,
            Self::Song(s) => s.track_id.into(),
        }
    }

    fn names(&self, sort: &SortKey) -> Vec<String> {
        match self {
            Self::Song(s) => s.title.clone().into_iter().collect(),
            Self::Tile(t) if *sort == SortKey::Year => {
                vec![t.year.map_or_else(|| "No year".into(), |y| y.to_string())]
            }
            Self::Tile(t) if t.round => [t.names.0.clone(), t.names.1.clone()]
                .into_iter()
                .flatten()
                .collect(),
            Self::Tile(t) if *sort == SortKey::Title => t.names.1.clone().into_iter().collect(),
            Self::Tile(t) => t.names.0.clone().into_iter().collect(),
        }
    }
}

enum Page {
    Loading,
    /// A failed read waits for backoff, a revision mismatch for the next refresh.
    Failed,
    Ready {
        rows: Vec<Option<Row>>,
        used: u64,
        /// Read before the last refresh, in the same order: read again once near.
        old: bool,
    },
}

/// A tile was clicked: the record, and where its art is in the window.
pub(crate) struct OpenAlbum {
    pub row: Arc<TileRow>,
    pub art: Bounds<Pixels>,
}

impl EventEmitter<OpenAlbum> for Wall {}
pub(crate) struct OpenSong {
    pub row: Arc<TileRow>,
    pub track: Id,
}
impl EventEmitter<OpenSong> for Wall {}

/// Go to Artist, from a record's menu.
pub(crate) struct OpenArtist {
    pub artist: Id,
    pub name: SharedString,
}

/// Fired when the wall's initial list outcome (`open` / `failed`) settles so
/// `Shell` can advance its launch presentation without observing every scroll
/// frame.
pub(crate) struct WallReady;

impl EventEmitter<WallReady> for Wall {}

impl EventEmitter<OpenArtist> for Wall {}

struct WallPage {
    total: u64,
    offset: u64,
    catalog_revision: u64,
    library_revision: u64,
    rows: Vec<Option<Row>>,
    sections: Vec<(String, usize)>,
}

async fn read_wall<M: Method<Params = ListParams, Result = ritornel_contract::Page<R>>, R>(
    client: &ritornel_client::Client,
    params: &ListParams,
    map: impl FnOnce(Vec<R>) -> Vec<Option<Row>>,
) -> Result<WallPage, ritornel_client::Error> {
    let p = client.call::<M>(params).await?;
    Ok(WallPage {
        total: p.total,
        offset: p.offset,
        catalog_revision: p.catalog_revision,
        library_revision: p.library_revision,
        rows: map(p.items),
        sections: p
            .sections
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.label, s.index as usize))
            .collect(),
    })
}

#[derive(Clone)]
struct Query {
    kind: WallKind,
    sort: SortKey,
    filter: Option<Filter>,
    by_match: bool,
    at: Option<i64>,
}

impl Query {
    fn live(&self) -> bool {
        self.sort == SortKey::Plays
            || self
                .filter
                .as_ref()
                .is_some_and(Filter::reads_mutable_state)
    }

    async fn list(
        &self,
        client: &ritornel_client::Client,
        offset: u64,
        limit: u64,
        include_sections: bool,
    ) -> Result<WallPage, ritornel_client::Error> {
        let params = ListParams {
            sort: Some(self.sort.clone()),
            filter: self.filter.clone(),
            as_of_at_ms: self.at,
            offset,
            limit: Some(limit),
            include_sections: (include_sections && self.kind != WallKind::Songs).then_some(true),
            ..ListParams::default()
        };
        match self.kind {
            WallKind::Songs => {
                read_wall::<TracksList, _>(client, &params, |songs| {
                    songs
                        .into_iter()
                        .map(|song| Some(Row::Song(Arc::new(song))))
                        .collect()
                })
                .await
            }
            WallKind::Artists => read_wall::<ArtistsList, _>(client, &params, artist_rows).await,
            WallKind::Albums => {
                read_wall::<AlbumsList, _>(client, &params, |items| {
                    items
                        .into_iter()
                        .map(|tile| {
                            let row = TileRow {
                                shown_release_id: tile.shown_release_id.filter(|_| self.by_match),
                                ..TileRow::of_album(tile)
                            };
                            Some(Row::Tile(Arc::new(row)))
                        })
                        .collect()
                })
                .await
            }
        }
    }

    async fn locate(
        &self,
        client: &ritornel_client::Client,
        what: Result<Subject, String>,
    ) -> Result<Option<Located>, ritornel_client::Error> {
        match self.kind {
            WallKind::Songs => {
                let target = match what {
                    Ok(Subject::Song(track_id)) => TrackLocateTarget::Track { track_id },
                    Err(text) => TrackLocateTarget::Prefix { text },
                    Ok(_) => return Ok(None),
                };
                let params = TracksLocateParams {
                    text: None,
                    filter: self.filter.clone(),
                    sort: Some(self.sort.clone()),
                    as_of_at_ms: self.at,
                    target,
                };
                Ok(Some(client.call::<TracksLocate>(&params).await?))
            }
            WallKind::Artists => {
                let target = match what {
                    Ok(Subject::Artist(id)) => ArtistLocateTarget::Artist {
                        artist_id: id.into(),
                    },
                    Err(text) => ArtistLocateTarget::Prefix { text },
                    Ok(_) => return Ok(None),
                };
                let params = ArtistsLocateParams {
                    text: None,
                    filter: self.filter.clone(),
                    sort: Some(self.sort.clone()),
                    as_of_at_ms: self.at,
                    target,
                };
                Ok(Some(client.call::<ArtistsLocate>(&params).await?))
            }
            WallKind::Albums => {
                let target = match what {
                    Ok(Subject::Album(album)) => AlbumLocateTarget::Album { album },
                    Err(text) => AlbumLocateTarget::Prefix { text },
                    Ok(_) => return Ok(None),
                };
                let params = AlbumsLocateParams {
                    text: None,
                    filter: self.filter.clone(),
                    sort: Some(self.sort.clone()),
                    as_of_at_ms: self.at,
                    target,
                };
                Ok(Some(client.call::<AlbumsLocate>(&params).await?))
            }
        }
    }
}

/// How long a kept read-only wall waits across a brief disconnect (including an
/// orderly server restart whose first look sees `Unreachable` or `NotRunning`)
/// before handing over to the disconnected launch view.
const RECONNECT_GRACE: Duration = Duration::from_millis(5_000);

/// Server and library identity of a wall kept read-only across a brief
/// reconnect.
#[derive(Clone, PartialEq, Eq)]
struct WallIdentity {
    server_id: Option<ritornel_contract::ServerId>,
    library_id: Option<ritornel_contract::LibraryId>,
    /// Display name shown in the title bar while reconnecting (hub name on a
    /// satellite, otherwise server name).
    name: String,
}

impl WallIdentity {
    fn of(net: &Net) -> Self {
        Self {
            server_id: net.client.descriptor().map(|d| d.server.server_id),
            library_id: net.library_id,
            name: net
                .hub
                .as_ref()
                .map_or_else(|| net.name.clone(), |h| h.name.clone()),
        }
    }

    /// Whether `net` still refers to the same server and library, so a kept
    /// wall can refresh in place instead of invalidating.
    fn same_library(&self, net: &Net) -> bool {
        if !net.holds {
            return false;
        }
        if crate::net::library_switched(true, self.library_id, net) {
            return false;
        }
        let next_server = net.client.descriptor().map(|d| d.server.server_id);
        if let (Some(a), Some(b)) = (self.server_id, next_server)
            && a != b
        {
            return false;
        }
        true
    }
}

/// State held while a populated wall stays painted read-only across a brief
/// reconnect; dropping `_grace` cancels the expiry timer on reconnect or
/// invalidation.
struct KeptWall {
    identity: WallIdentity,
    _grace: gpui::Task<()>,
}

pub(crate) struct Wall {
    link: gpui::Entity<Link>,
    /// The session the wall reads through, while there is one.
    net: Option<Arc<Net>>,
    /// Present while a populated wall is kept read-only across a brief
    /// disconnect (actions gated until the session returns or grace expires).
    kept: Option<KeptWall>,
    _link: gpui::Subscription,
    _matches: gpui::Subscription,
    _link_state: gpui::Subscription,
    /// Settings › Appearance, followed.
    _looks: gpui::Subscription,
    _playing: gpui::Subscription,
    /// The task that takes covers in for this session.
    arrivals: Option<gpui::Task<()>>,
    /// Whether the initial list read failed.
    failed: bool,
    /// Whether it could not because the hub did not answer, so that it is
    /// read again once the hub does.
    failed_for_hub: bool,
    /// Whether the initial list page has loaded.
    open: bool,
    /// Per-session latch set once any list response settles without failing;
    /// cleared only on session start or end so filter/sort/collection edits
    /// never flash the launch waiting view.
    ever_listed: bool,
    /// Whether the background `Songs` total check has settled (succeeded or
    /// failed) for the current session, so an empty Artists/Albums view knows
    /// whether the library is truly empty or holds loose songs.
    songs_checked: bool,
    /// Unique identity of this `Wall` instance so a `Visit` saved from a
    /// closed window never aliases this wall's `visit_serial` or `epoch`.
    wall_id: u64,
    /// Bumped on every wall/session change or full refresh so stale page
    /// or locate replies are ignored.
    epoch: u64,
    /// Identifies the last snapshot. A refresh can replace every row while
    /// the wall is hidden without changing which visit it represents.
    visit_serial: u64,
    total: usize,
    sections: Vec<(String, usize)>,
    pages: HashMap<usize, Page>,
    pages_in_flight: usize,
    pub covers: Cache,
    wants: Option<watch::Sender<Arc<Wants>>>,
    pub loader: Arc<Mutex<LoaderCounts>>,
    /// Measured from the expanded header. Opening Filters moves the minimum
    /// offset (scroll_start) from zero to COLLAPSE. At the top we follow that
    /// minimum. Further down the offset already includes the collapse, so
    /// keeping it unchanged holds the same row against the moving panel.
    pub top: f32,
    layout: Option<Layout>,
    pub motion: Motion,
    frame: u64,
    /// The covers in view last frame, for whether one arriving fades.
    in_view: HashSet<Id>,
    /// The rows in view last frame, for counting tiles that came into view unfinished.
    seen: HashSet<usize>,
    pub fling: Option<Fling>,
    pub stats: Stats,
    /// Where the page area starts in the window.
    pub origin_y: f32,
    /// The tile selected, by typing its name or with the arrow keys: a row
    /// of the view, not the focus, so it outlasts scrolling and a visit to
    /// its page.
    pub selected: Option<Selected>,
    /// The tile whose context menu is open, which wears the ring meanwhile.
    pub menu_open: Option<Subject>,
    header_menu: Option<HeaderMenu>,
    counts: Counts,
    panel: filters::Panel,
    panel_time: i64,
    filter_search: Option<(gpui::Entity<crate::input::Field>, gpui::Subscription)>,
    /// What has been typed to find a name, and when the last key was.
    typed: String,
    /// What the lozenge says: what was typed, and the name found cut where
    /// the typing ends, or `None` for nothing found.
    shown: Option<(String, Option<Cut>)>,
    /// Puts the typed name away a second after the last key.
    typing_ends: Option<gpui::Task<()>>,
    /// Bumped with each question, so that only the last key's answer counts.
    asked: u64,
    /// The wall's left margin last frame.
    gutter: f32,
    trim_wake: Option<gpui::Task<()>>,
    scroll_wake: Option<gpui::Task<()>>,
    here_wake: Option<gpui::Task<()>>,
    /// The tile whose cover is travelling back to it.
    pub away: Option<Subject>,
    /// Where the index of letters is anchored when open.
    index_anchor: Option<ritornel_ui::OverlayAnchor>,
    /// Focus scope owned by the open letter index popover.
    index_focus: gpui::FocusHandle,
    /// Last measured window bounds of the wall root, for converting letter
    /// coordinates into window space.
    origin: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The page area's height last frame.
    viewport: f32,
    /// The catalog revision the loaded wall pages match.
    revision: u64,
    /// A refresh of the wall under way, or waiting its turn, and when
    /// the last began: at most one a second.
    replacing: Option<gpui::Task<()>>,
    last_replace: Option<Instant>,
    freshness: crate::stage::Freshness,
    replace_again: bool,
    /// The session is new: whatever the revision, the next refresh keeps no page.
    new_session: bool,
    /// A refresh that failed, tried again when the wait after it ends.
    replace_failed: bool,
    /// The wait after a read failed, while it lasts: nothing is read
    /// meanwhile. Its end asks again for what failed.
    retrying: Option<gpui::Task<()>>,
    /// Reads failed in a row, for how long the next wait is.
    failures: u32,
    /// After a refresh, the row to keep where it was on screen. A refresh
    /// before the next draw finds it again by its subject.
    pending_anchor: Option<Anchor>,
    /// Deferred type-to-find jump waiting for `replace` to catch up.
    pending_jump: bool,
    /// Bumped with each open or refresh, and whenever the wall or the
    /// session changes: an answer to any but the latest is let go.
    opening: u64,
    /// The newest catalog revision seen in a library event or page response:
    /// newer than `self.revision` triggers a wall refresh.
    heard_revision: u64,
    heard_library_revision: u64,
    /// The newest library revision that another cover came with, which no wall
    /// may miss while it opens.
    heard_artwork_revision: u64,
    /// Match counts can legitimately be newer than the wall behind them.
    match_revision: u64,
    library_revision: u64,
    totals: HashMap<WallKind, u64>,
    /// Which wall, in which order, and whether the large letters stand beside it.
    pub kind: WallKind,
    style: Style,
    rules: Rules,
    filters_open: bool,
    pub order: Order,
    letters: bool,
    /// The stretch past either end.
    elastic: crate::elastic::Elastic,
    /// Coming up from an artist's page, the one you came from, to scroll
    /// to once the Artists wall is open, and to mark for a moment.
    reveal: Option<Id>,
    locating: Option<gpui::Task<()>>,
    reveal_at: Option<usize>,
    /// Bumped as the wall is moved (a scroll, a jump, the arrows, a
    /// reveal): a refresh asked before it keeps no anchor from before it.
    moved: u64,
    here: Option<(Id, Instant)>,
    /// Back from an artist's page, theirs settles into place.
    settling: Option<(Id, Instant)>,
    /// The player, which the menus play through.
    pub player: gpui::Entity<crate::player::Player>,
    /// `(wall_id, serial)` of a parked visit already applied during pre-present
    /// setup so `Shell::new`'s `restore()` handoff keeps the pre-loaded pages.
    restored_from: Option<(u64, u64)>,
}

impl Wall {
    pub(crate) fn new(
        link: gpui::Entity<Link>,
        player: gpui::Entity<crate::player::Player>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_visit(link, player, None, cx)
    }

    pub(crate) fn new_with_visit(
        link: gpui::Entity<Link>,
        player: gpui::Entity<crate::player::Player>,
        visit: Option<&Visit>,
        cx: &mut Context<Self>,
    ) -> Self {
        // 96 MB of pixels: at 2x about 260 covers of 300 pixels square, at
        // 1x four times as many, capped by `covers_capacity`.
        let budget = cover_budget();
        let followed = cx.subscribe(&link, |wall, _, event: &LinkEvent, cx| match event {
            LinkEvent::Connected(net) => wall.start(Arc::clone(net), cx),
            LinkEvent::Restated(net) => wall.restated(Arc::clone(net), cx),
            LinkEvent::Away => wall.end(cx),
            LinkEvent::Server(ritornel_contract::Event::Library(event)) => {
                wall.heard_library_revision =
                    wall.heard_library_revision.max(event.library_revision);
                // A cover raises no catalog revision.
                let has_covers = covers::have_changed(event);
                if has_covers {
                    wall.heard_artwork_revision =
                        wall.heard_artwork_revision.max(event.library_revision);
                    wall.covers.retry_missing();
                }
                if (has_covers || wall.tracks_changes())
                    && event.library_revision > wall.library_revision
                {
                    wall.schedule_replace(cx);
                } else if event.changed.is_empty()
                    || !event.changed.iter().all(|change| {
                        matches!(
                            change,
                            ritornel_contract::LibraryChange::Stats
                                | ritornel_contract::LibraryChange::Ratings
                        )
                    })
                {
                    wall.heard_library(event.catalog_revision, cx);
                }
            }
            LinkEvent::Server(_) => {}
        });
        let matches = cx.subscribe(
            &link,
            |wall: &mut Self, _, hint: &crate::link::CreditsChanged, cx| {
                if let Some(revision) = hint.identification {
                    wall.match_revision = wall.match_revision.max(revision);
                    wall.matches_changed(revision, cx);
                }
            },
        );
        // If a brief reconnect turns into a preparing upgrade or terminal stop,
        // drop the kept read-only wall at once so the launch view takes over.
        let link_state = cx.observe(&link, |wall: &mut Self, link, cx| {
            if wall.is_stale() && !Self::brief_reconnect(link.read(cx)) {
                wall.invalidate_kept(cx);
            }
        });
        // The large letters follow Settings › Appearance at once.
        let looks = cx.observe_global::<crate::remember::Looks>(|wall: &mut Self, cx| {
            let letters = crate::remember::looks(cx).letters;
            if wall.letters != letters {
                wall.letters = letters;
                cx.notify();
            }
        });
        let playing = cx.observe(&player, |wall: &mut Self, _, cx| {
            if wall.kind == WallKind::Songs {
                cx.notify();
            }
        });
        let now = link.read(cx).net();
        let mut wall = Self {
            link,
            player,
            elastic: crate::elastic::Elastic::default(),
            reveal: None,
            locating: None,
            reveal_at: None,
            moved: 0,
            here: None,
            settling: None,
            net: None,
            kept: None,
            _link: followed,
            _matches: matches,
            _link_state: link_state,
            _looks: looks,
            _playing: playing,
            arrivals: None,
            failed: false,
            failed_for_hub: false,
            open: false,
            ever_listed: false,
            songs_checked: false,
            wall_id: NEXT_WALL_ID.fetch_add(1, Ordering::Relaxed),
            epoch: 0,
            visit_serial: 0,
            total: 0,
            sections: Vec::new(),
            pages: HashMap::new(),
            pages_in_flight: 0,
            covers: Cache::new(budget),
            wants: None,
            loader: Arc::default(),
            top: 0.,
            layout: None,
            motion: Motion::default(),
            frame: 0,
            in_view: HashSet::new(),
            seen: HashSet::new(),
            fling: None,
            stats: Stats::default(),
            origin_y: TITLE_BAR,
            selected: None,
            menu_open: None,
            header_menu: None,
            counts: Counts::default(),
            panel: Default::default(),
            panel_time: crate::away::now_ms(),
            filter_search: None,
            rules: Rules::default(),
            filters_open: false,
            typed: String::new(),
            shown: None,
            typing_ends: None,
            asked: 0,
            gutter: 40.,
            trim_wake: None,
            scroll_wake: None,
            here_wake: None,
            away: None,
            index_anchor: None,
            index_focus: cx.focus_handle(),
            origin: Rc::default(),
            viewport: 600.,
            revision: 0,
            replacing: None,
            last_replace: None,
            freshness: Default::default(),
            replace_again: false,
            new_session: false,
            replace_failed: false,
            retrying: None,
            failures: 0,
            pending_anchor: None,
            pending_jump: false,
            opening: 0,
            heard_revision: 0,
            heard_library_revision: 0,
            heard_artwork_revision: 0,
            match_revision: 0,
            library_revision: 0,
            totals: HashMap::new(),
            kind: WallKind::Artists,
            style: Style::Grid,
            order: BY_NAME,
            letters: true,
            restored_from: None,
        };
        let remembered = crate::remember::load();
        wall.letters = crate::remember::looks(cx).letters;
        if let Some(visit) = visit {
            wall.apply_visit(visit);
            wall.restored_from = Some((visit.wall_id, visit.serial));
        } else {
            wall.kind = WallKind::ALL
                .into_iter()
                .find(|k| k.name() == remembered.wall)
                .unwrap_or(WallKind::Artists);
            wall.style = wall.kind.saved_style(&remembered);
            wall.order = remembered_order(wall.kind, &remembered);
        }
        if let Some(net) = now {
            wall.start(net, cx);
        }
        cx.on_release(|wall, cx| {
            wall.covers.drain(None, cx);
        })
        .detach();
        wall
    }

    fn accept_revision(&mut self, revision: u64) {
        if self.revision != revision {
            self.revision = revision;
            self.totals.clear();
            self.songs_checked = false;
            self.counts.clear();
            self.covers.retry_missing();
        }
    }

    /// Drops decoded artwork and cached layout when switching to a different
    /// server or library so nothing from the previous library remains visible.
    fn clear_library_cache(&mut self, cx: &mut Context<Self>) {
        self.covers.drain(None, cx);
        self.layout = None;
        self.sections.clear();
        self.total = 0;
        self.top = 0.;
    }

    /// A session began: the covers are loaded through it, and the view is
    /// opened again. A wall kept read-only across a brief reconnect refreshes
    /// in place when the server and library match, or invalidates otherwise.
    fn start(&mut self, net: Arc<Net>, cx: &mut Context<Self>) {
        let kept = self.kept.take();
        let same = kept.as_ref().is_some_and(|k| k.identity.same_library(&net));
        let preserve = same && self.open;
        let switched_away = kept.is_some() && !same;
        if switched_away {
            self.clear_library_cache(cx);
        } else {
            self.covers.retry_missing();
        }
        let net_holds = net.holds;
        let (wants, mut arrived, loader) = covers::start(Arc::clone(&net));
        self.arrivals = Some(cx.spawn(async move |this, cx| {
            while let Some(first) = arrived.next().await {
                let mut batch = vec![first];
                while let Ok(more) = arrived.try_recv() {
                    batch.push(more);
                }
                let alive = this.update(cx, |wall, cx| {
                    let expected_px = wall.wants.as_ref().map_or(0, |sender| sender.borrow().px);
                    for arrived in batch {
                        let frame = wall.frame;
                        let in_view = &wall.in_view;
                        wall.covers.land(
                            arrived,
                            expected_px,
                            |art| in_view.contains(&art),
                            frame,
                            cx,
                        );
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
        self.wants = Some(wants);
        self.loader = loader;
        self.net = Some(net);
        // Revisions are the server's: another may count from elsewhere.
        self.counts.clear();
        self.panel.lists.clear();
        self.update_support();
        self.heard_revision = 0;
        self.match_revision = 0;
        self.heard_library_revision = 0;
        self.heard_artwork_revision = 0;
        self.totals.clear();
        self.header_menu = None;
        self.panel.pending = None;
        self.failed = false;
        self.failed_for_hub = false;
        self.retrying = None;
        self.failures = 0;
        if preserve {
            // Same server and library: keep cached pages, scroll position,
            // keyboard selection, and decoded covers, then refresh in place
            // around the current anchor (`accept_revision` accepts a lower
            // revision after a restore).
            self.opening += 1;
            self.replacing = None;
            self.replace_again = false;
            self.replace_failed = false;
            self.new_session = true;
            self.schedule_replace(cx);
            cx.notify();
            return;
        }
        let pre_restored = self.restored_from.is_some();
        let kept_anchor = pre_restored.then_some(self.pending_anchor).flatten();
        let kept_selected = pre_restored.then(|| self.selected.clone()).flatten();
        let kept_jump = pre_restored && self.pending_jump;
        self.revision = 0;
        self.library_revision = 0;
        self.visit_serial += 1;
        self.forget_asks();
        if pre_restored {
            self.pending_anchor = kept_anchor;
            self.selected = kept_selected;
            self.pending_jump = kept_jump;
        }
        self.open = false;
        self.ever_listed = false;
        self.songs_checked = false;
        self.epoch += 1;
        self.pages.clear();
        self.pages_in_flight = 0;
        // A server with no library has no wall to open until it has one.
        if net_holds {
            self.open(cx);
        }
        cx.notify();
    }

    /// The server says something new of itself. A library it did not hold
    /// when the session began, or a different hub/library, is opened at once.
    fn restated(&mut self, net: Arc<Net>, cx: &mut Context<Self>) {
        let opens = net.holds && !self.net.as_ref().is_some_and(|held| held.holds);
        let switched = self
            .net
            .as_deref()
            .is_some_and(|held| crate::net::library_switched(held.holds, held.library_id, &net));
        // The hub is back: what its absence kept from being read is read.
        let back = self
            .net
            .as_deref()
            .is_some_and(|held| crate::away::back(held, &net))
            || (crate::away::away(&net).is_none() && self.failed && self.failed_for_hub);
        if opens || switched {
            if switched {
                self.restored_from = None;
                self.clear_library_cache(cx);
            }
            self.start(net, cx);
            return;
        }
        let matched = self.panel.supports_match(self.kind);
        let previous = self.listening_supported();
        self.net = Some(net);
        self.update_support();
        let changed = previous != self.listening_supported()
            || matched != self.panel.supports_match(self.kind);
        if changed
            && (self.rules.by_match()
                || self.rules.needs_listening()
                || (self.kind == WallKind::Artists
                    && (self.order == BY_PLAYS || self.filters_open)))
        {
            self.forget_asks();
            self.open = false;
            self.try_again(cx);
        } else if back {
            self.resume(cx);
        } else {
            if changed {
                self.count_options(cx);
            }
            cx.notify();
        }
    }

    /// The hub is back, once: a wall that could not be opened is opened, and
    /// an open list held through the hub, which went with it, is refreshed,
    /// keeping the row at the top where it is. What failed is asked for again.
    fn resume(&mut self, cx: &mut Context<Self>) {
        self.covers.retry_missing();
        self.match_revision = 0;
        self.heard_revision = 0;
        self.heard_library_revision = 0;
        self.heard_artwork_revision = 0;
        self.retrying = None;
        self.failures = 0;
        self.pages.retain(|_, page| !matches!(page, Page::Failed));
        // Not opened, or still opening through the hub that went: opened
        // again, and an answer to the open before is let go.
        let holds = self.net.as_ref().is_some_and(|net| net.holds);
        if self.failed || (!self.open && holds) {
            self.try_again(cx);
            return;
        }
        if self.open {
            // A refresh asked before the hub went is let go.
            self.opening += 1;
            self.replacing = None;
            self.replace_again = false;
            self.replace_failed = false;
            self.new_session = true;
            self.schedule_replace(cx);
        }
        cx.notify();
    }

    /// Whether the satellite's hub is away: nothing is read through it
    /// until it is back, when the wall resumes.
    fn hub_away(&self) -> bool {
        self.net
            .as_deref()
            .is_some_and(|net| crate::away::away(net).is_some())
    }

    /// Whether reads wait: for the hub, or for the wait after a failure.
    fn held_back(&self) -> bool {
        self.hub_away() || self.retrying.is_some()
    }

    /// A read failed: nothing is read until a wait ends, longer after each
    /// failure in a row. Then what failed is asked for again.
    fn wait_to_retry(&mut self, cx: &mut Context<Self>) {
        if self.retrying.is_some() {
            return;
        }
        let wait = RETRY_FIRST
            .saturating_mul(1 << self.failures.min(5))
            .min(RETRY_MOST);
        self.failures += 1;
        self.retrying = Some(cx.spawn(async move |wall, cx| {
            cx.background_executor().timer(wait).await;
            let _ = wall.update(cx, |wall, cx| {
                wall.retrying = None;
                // Away, the hub's return asks again instead.
                if wall.hub_away() {
                    return;
                }
                wall.pages.retain(|_, page| !matches!(page, Page::Failed));
                if std::mem::take(&mut wall.replace_failed) {
                    wall.schedule_replace(cx);
                }
                cx.notify();
            });
        }));
    }

    /// Whether `link` is in a brief reconnect window (dropped or restarting
    /// with no preparing upgrade or terminal error). `Unreachable` and
    /// `NotRunning` are included for the bounded `RECONNECT_GRACE` window
    /// because an orderly server restart closes sessions before clearing
    /// `server.json` or restarting.
    fn brief_reconnect(link: &Link) -> bool {
        link.preparing.is_none()
            && matches!(
                link.state,
                State::Away {
                    why: Why::Lost | Why::Starting | Why::Unreachable | Why::NotRunning,
                    ..
                }
            )
    }

    /// Drops the kept read-only wall when grace expires, the server prepares,
    /// or a terminal failure arrives.
    fn invalidate_kept(&mut self, cx: &mut Context<Self>) {
        if self.kept.take().is_some() {
            self.covers.drain(None, cx);
        }
        self.forget_asks();
        self.net = None;
        self.wants = None;
        self.arrivals = None;
        self.open = false;
        self.ever_listed = false;
        self.songs_checked = false;
        self.epoch += 1;
        self.header_menu = None;
        self.index_anchor = None;
        self.panel.pending = None;
        self.pages.clear();
        self.pages_in_flight = 0;
        cx.notify();
    }

    /// The session ended: during a brief reconnect a populated wall stays
    /// visible read-only with its scroll position and decoded artwork intact
    /// for up to `RECONNECT_GRACE`; otherwise what was read is cleared.
    fn end(&mut self, cx: &mut Context<Self>) {
        // Subsequent failed reconnect polls emit `LinkEvent::Away` again while
        // `self.net` is already `None`; keep the wall and original grace timer.
        if self.is_stale() && Self::brief_reconnect(self.link.read(cx)) {
            return;
        }
        let identity = self
            .net
            .as_deref()
            .filter(|net| net.holds)
            .map(WallIdentity::of);
        let keep = self.open
            && !self.failed
            && self.total > 0
            && Self::brief_reconnect(self.link.read(cx));
        if keep && let Some(identity) = identity {
            let grace = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(RECONNECT_GRACE).await;
                let _ = this.update(cx, |wall, cx| {
                    if wall.is_stale() {
                        wall.invalidate_kept(cx);
                    }
                });
            });
            self.kept = Some(KeptWall {
                identity,
                _grace: grace,
            });
            self.net = None;
            self.wants = None;
            self.arrivals = None;
            self.header_menu = None;
            self.index_anchor = None;
            self.panel.pending = None;
            self.pages_in_flight = 0;
            self.epoch += 1;
            if let Some(selected) = &mut self.selected {
                selected.epoch = self.epoch;
            }
            self.opening += 1;
            self.replacing = None;
            self.locating = None;
            self.replace_again = false;
            self.replace_failed = false;
            self.retrying = None;
            self.failures = 0;
            cx.notify();
            return;
        }
        self.invalidate_kept(cx);
    }

    /// Lets go of every open and refresh under way: their answers are
    /// for a wall, an order or a session since left.
    fn forget_asks(&mut self) {
        self.opening += 1;
        self.replacing = None;
        self.freshness.clear_missed();
        self.locating = None;
        self.selected = None;
        self.reveal_at = None;
        self.replace_again = false;
        self.replace_failed = false;
        self.pending_anchor = None;
        self.pending_jump = false;
        // A wait after failures is the old wall's.
        self.retrying = None;
        self.failures = 0;
    }

    /// How the wall is laid out: under headings of time for a date, else
    /// under letters in their lane, or under small headings with the large
    /// letters turned off.
    fn shape(&self) -> Shape {
        if self.style.list() {
            Shape::List
        } else if self.order.key == SortKey::Plays {
            Shape::Plain
        } else if self.order.dated {
            Shape::Dated
        } else if self.letters {
            Shape::Lettered
        } else {
            Shape::Headed
        }
    }

    fn update_support(&mut self) {
        let Some(desc) = self.net.as_ref().and_then(|net| net.client.descriptor()) else {
            return;
        };
        self.panel.note_lists(
            desc.server.role,
            desc.hub_contract_version,
            desc.server.lists,
        );
    }

    fn unsupported_rules(&self) -> bool {
        (!self.listening_supported() && self.rules.needs_listening())
            || (!self.panel.supports_match(self.kind) && self.rules.by_match())
    }

    fn listening_supported(&self) -> bool {
        self.panel.supports_listening(self.kind)
    }

    fn orders(&self) -> &'static [Order] {
        if self.kind == WallKind::Artists && !self.listening_supported() {
            &[BY_NAME]
        } else {
            self.kind.orders()
        }
    }

    fn tile_plays(&self) -> bool {
        self.listening_supported()
            && self.kind != WallKind::Songs
            && (self.order.key == SortKey::Plays || self.rules.shows_plays())
    }

    fn query(&self) -> Query {
        self.rules.query(self.kind, self.order.key.clone())
    }

    /// The shell remembers only an explicit choice on an ordinary visit.
    pub(crate) fn remember(&self) {
        let mut remembered = crate::remember::load();
        remembered.wall = self.kind.name().to_owned();
        remembered
            .layouts
            .insert(self.kind.name().into(), self.style.id().into());
        match self.kind {
            WallKind::Albums => remembered.albums_sort = self.order.id.to_owned(),
            WallKind::Songs => remembered.songs_sort = self.order.id.to_owned(),
            WallKind::Artists => {}
        }
        crate::remember::save(&remembered);
    }

    pub(crate) fn collection(&mut self, kind: WallKind, cx: &mut Context<Self>) {
        let prefs = crate::remember::load();
        self.reset(kind, remembered_order(kind, &prefs), cx);
        self.style = kind.saved_style(&prefs);
        self.open(cx);
        cx.notify();
    }

    pub(crate) fn edit(&mut self, choice: &Choice, cx: &mut Context<Self>) {
        if let Choice::Display(style) = choice {
            if self.kind.styles().contains(style) && self.style != *style {
                self.style = *style;
                self.visit_serial += 1;
                self.elastic.reset();
                cx.notify();
            }
            return;
        }
        let (order, rules) = match choice {
            Choice::Order(order) if *order != self.order && self.orders().contains(order) => {
                (order.clone(), self.rules)
            }
            Choice::Filter(rule) => (
                self.order.clone(),
                rule.map_or_else(Rules::default, |rule| {
                    self.rules.toggle(rule, self.panel_time)
                }),
            ),
            _ => return,
        };
        let panel = self.filters_open;
        self.clear_typed();
        self.index_anchor = None;
        self.menu_open = None;
        self.header_menu = None;
        self.here = None;
        self.settling = None;
        if matches!(choice, Choice::Filter(_)) && self.layout.is_some() && !self.failed {
            // The old pages stay painted but inert until the first new page arrives.
            self.forget_asks();
            self.epoch += 1;
            self.open = false;
            self.panel.pending.get_or_insert_with(Instant::now);
            self.elastic.reset();
        } else {
            self.reset(self.kind, order, cx);
        }
        self.rules = rules;
        self.filters_open = panel;
        self.open(cx);
        cx.notify();
    }

    fn reset(&mut self, kind: WallKind, order: Order, cx: &mut Context<Self>) {
        if self.kept.take().is_some() {
            self.covers.drain(None, cx);
        }
        if self.net.is_none() {
            self.ever_listed = false;
            self.songs_checked = false;
        }
        self.visit_serial += 1;
        self.open = false;
        self.epoch += 1;
        self.reveal = None;
        self.forget_asks();
        if self.kind != kind {
            self.counts.clear();
        }
        self.panel.pending = None;
        self.panel.snap = true;
        self.rules = Rules::default();
        self.filters_open = false;
        self.kind = kind;
        self.order = order;
        self.pages.clear();
        self.pages_in_flight = 0;
        self.total = 0;
        self.sections.clear();
        self.layout = None;
        self.top = 0.;
        self.elastic.reset();
        self.failed = false;
    }

    pub(crate) fn by_release(&mut self, release: RecordType, cx: &mut Context<Self>) -> Rc<Visit> {
        let prefs = crate::remember::load();
        self.reset(
            WallKind::Albums,
            remembered_order(WallKind::Albums, &prefs),
            cx,
        );
        self.style = self.kind.saved_style(&prefs);
        self.panel_time = crate::away::now_ms();
        self.rules = self.rules.toggle(Rule::Type(release), self.panel_time);
        self.filters_open = true;
        self.prepare_filters();
        self.open(cx);
        cx.notify();
        self.visit()
    }

    fn anchor(&mut self) -> Option<Anchor> {
        if self.panel.pending.is_some() {
            return None;
        }
        if let Some(anchor) = self.pending_anchor {
            return Some(anchor);
        }
        let layout = self.layout.as_ref()?;
        let top = self.top - HEADER;
        if top + STRIP <= 0. {
            return None;
        }
        let index = layout.index_at(top + STRIP);
        let screen = layout.y_of(index) - top;
        Some(Anchor {
            index,
            subject: self.entry(index)?.subject(),
            screen,
            settled: true,
        })
    }

    pub(crate) fn visit(&mut self) -> Rc<Visit> {
        self.visit_serial += 1;
        Rc::new(Visit {
            wall_id: self.wall_id,
            serial: self.visit_serial,
            kind: self.kind,
            style: self.style,
            rules: self.rules,
            filters_open: self.filters_open,
            order: self.order.clone(),
            top: if self.panel.pending.is_some() {
                0.
            } else {
                self.top
            },
            anchor: self.anchor(),
            selected: self.selected.clone(),
            reveal: self.reveal,
            pending_jump: self.pending_jump,
            epoch: self.epoch,
        })
    }

    pub(crate) fn leave(&mut self, cx: &mut Context<Self>) -> Rc<Visit> {
        self.clear_typed();
        self.index_anchor = None;
        self.menu_open = None;
        self.header_menu = None;
        self.drop_filter_search(cx);
        self.panel.artist_request = None;
        self.here = None;
        self.settling = None;
        self.elastic.reset();
        self.visit()
    }

    fn apply_visit(&mut self, visit: &Visit) {
        self.panel.snap = true;
        self.kind = visit.kind;
        self.style = visit.style;
        self.order = visit.order.clone();
        self.rules = visit.rules;
        self.prepare_filters();
        self.panel_time = self.rules.instant().unwrap_or_else(crate::away::now_ms);
        self.filters_open = visit.filters_open;
        self.top = visit.top;
        self.pending_anchor = visit.anchor.map(|a| Anchor {
            settled: false,
            ..a
        });
        self.selected = visit.selected.clone();
        self.pending_jump = visit.pending_jump;
        self.reveal = visit.reveal;
    }

    /// Replaying a visit never changes the saved collection or sort.
    pub(crate) fn restore(&mut self, visit: &Visit, cx: &mut Context<Self>) {
        if self.restored_from.take() == Some((visit.wall_id, visit.serial)) && self.net.is_some() {
            return;
        }
        let same_wall = self.wall_id == visit.wall_id;
        if same_wall && self.visit_serial == visit.serial {
            return;
        }
        // A grid line can hold several list rows. Apply the anchor in its
        // original layout rather than rounding it to the start of this line.
        if self
            .layout
            .as_ref()
            .is_some_and(|layout| layout.style != visit.style)
        {
            self.layout = None;
        }
        self.panel.snap = true;
        self.style = visit.style;
        if same_wall && self.open && self.epoch == visit.epoch && self.replacing.is_none() {
            self.filters_open = visit.filters_open;
            self.locating = None;
            self.reveal = None;
            self.reveal_at = None;
            if let Some(artist) = visit.reveal {
                self.locate(artist, cx);
            }
            self.note_move();
            self.top = visit.top;
            self.selected = visit.selected.clone();
            self.pending_jump = visit.pending_jump;
            self.pending_anchor = visit.anchor;
            if let Some(anchor) = visit.anchor.filter(|a| a.settled)
                && let Some(layout) = &self.layout
            {
                self.top = (HEADER + layout.y_of(anchor.index) - anchor.screen).max(0.);
                self.pending_anchor = None;
            }
        } else {
            self.reset(visit.kind, visit.order.clone(), cx);
            self.apply_visit(visit);
            self.open(cx);
        }
        cx.notify();
    }

    /// Leave room above a jump for the heading or, with letters alongside,
    /// the same gap that keyboard navigation keeps around the focused tile.
    pub(crate) fn jump(&mut self, index: usize) {
        let Some(layout) = &self.layout else { return };
        let under = match layout.shape {
            Shape::Dated => layout::HEADING + layout::HEADING_GAP,
            Shape::Headed => layout::LETTER_HEADING,
            Shape::Lettered | Shape::List | Shape::Plain => layout::GAP_Y,
        };
        self.top = if layout.y_of(index) == layout.y_of(0) {
            self.scroll_start()
        } else {
            (HEADER + layout.y_of(index) - STRIP - under).max(self.scroll_start())
        };
        self.elastic.reset();
        self.note_move();
    }

    /// The wall was moved: no refresh asked before puts it back.
    fn note_move(&mut self) {
        self.moved += 1;
        self.pending_anchor = None;
    }

    /// Up from an artist's page: returns to the Artists wall at that artist,
    /// highlighting their tile briefly.
    pub(crate) fn reveal(&mut self, artist: Id, cx: &mut Context<Self>) {
        self.selected = None;
        self.pending_jump = false;
        if self.kind != WallKind::Artists || self.rules.active().next().is_some() {
            self.reset(WallKind::Artists, BY_NAME, cx);
            self.style = WallKind::Artists.saved_style(&crate::remember::load());
            self.reveal = Some(artist);
            self.open(cx);
            cx.notify();
        } else {
            self.locate(artist, cx);
        }
    }

    /// Marks an artist's tile for a moment: the one you came up from.
    pub(crate) fn mark(&mut self, artist: Id, cx: &mut Context<Self>) {
        crate::debug(format_args!("wall: marking {artist}"));
        // With Reduce motion, the highlight ring is not drawn at all.
        if crate::platform::reduce_motion() {
            return;
        }
        self.here = Some((artist, Instant::now()));
        self.here_wake = None;
        cx.notify();
    }

    /// Where a record's or an artist's tile is, among the rows read.
    pub(crate) fn index_of(&self, subject: Subject) -> Option<usize> {
        self.pages.iter().find_map(|(page, held)| match held {
            Page::Ready { rows, .. } => rows
                .iter()
                .position(|row| row.as_ref().is_some_and(|row| row.subject() == subject))
                .map(|at| page * PAGE + at),
            Page::Loading | Page::Failed => None,
        })
    }

    /// Back from an artist's page, their tile settles into place: from a
    /// little larger to its size (`motion.ts`, `settle`).
    pub(crate) fn settle(&mut self, artist: Id, cx: &mut Context<Self>) {
        crate::debug(format_args!("wall: settling {artist}"));
        if crate::platform::reduce_motion() {
            return;
        }
        self.settling = Some((artist, Instant::now()));
        cx.notify();
    }

    /// Finds where an artist is on the wall, and scrolls there.
    fn locate(&mut self, artist: Id, cx: &mut Context<Self>) {
        self.mark(artist, cx);
        self.reveal = Some(artist);
        let Some(net) = self.net.clone() else {
            return;
        };
        if !self.open {
            return;
        }
        let client = Arc::clone(&net.client);
        let asked_epoch = self.epoch;
        let query = self.query();
        let located = net
            .rt()
            .spawn(async move { query.locate(&client, Ok(Subject::Artist(artist))).await });
        self.reveal_at = None;
        self.locating = Some(cx.spawn(async move |wall, cx| {
            let located = located.await;
            crate::debug(format_args!("wall: located {located:?}"));
            wall.update(cx, |wall, cx| {
                if wall.epoch != asked_epoch {
                    return;
                }
                let Ok(Ok(Some(located))) = located else {
                    wall.reveal = None;
                    return;
                };
                wall.heard_revision = wall.heard_revision.max(located.catalog_revision);
                if located.catalog_revision <= wall.revision {
                    wall.reveal_at = located.index.map(|index| index as usize);
                    if wall.reveal_at.is_none() {
                        wall.reveal = None;
                    }
                } else {
                    wall.heard_library(located.catalog_revision, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub(crate) fn open_index(
        &mut self,
        anchor: ritornel_ui::OverlayAnchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_stale() {
            return;
        }
        self.index_anchor = Some(anchor);
        let this = cx.entity().downgrade();
        ritornel_ui::OverlayHost::open(
            WALL_INDEX_ID,
            Some(self.index_focus.clone()),
            move |cx| {
                let _ = this.update(cx, |wall, cx| {
                    wall.index_anchor = None;
                    cx.notify();
                });
            },
            window,
            cx,
        );
        cx.notify();
    }

    fn close_index_overlay(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.index_anchor = None;
        ritornel_ui::OverlayHost::close(WALL_INDEX_ID, restore_focus, window, cx);
        cx.notify();
    }

    /// The index of letters, anchored to the letter that opened it: quiet,
    /// small and faint; a letter with nothing filed under it is faded.
    /// Clicking anywhere else dismisses it without clicking through.
    fn index(
        &self,
        anchor: ritornel_ui::OverlayAnchor,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let groups: Vec<(String, usize)> = self
            .layout
            .as_ref()
            .map(|layout| {
                layout
                    .groups
                    .iter()
                    .map(|group| (group.label.clone(), group.start))
                    .collect()
            })
            .unwrap_or_default();
        let letters: Vec<String> = ('A'..='Z')
            .map(String::from)
            .chain(std::iter::once("#".to_owned()))
            .collect();
        let buttons = letters.into_iter().map(|letter| {
            let start = groups
                .iter()
                .find(|(label, _)| *label == letter)
                .map(|(_, start)| *start);
            let button = div()
                .id(SharedString::from(format!("index-{letter}")))
                .w(px(26.))
                .h(px(26.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::dim())
                .child(letter.clone());
            match start {
                Some(start) => button
                    .keyboard_button(format!("Jump to {letter}"), theme::focus_ring())
                    .hover(|style| theme::hovered_ink(theme::hovered(style)))
                    .active(theme::pressed)
                    .on_click(
                        cx.listener(move |wall, event: &gpui::ClickEvent, window, cx| {
                            if wall.is_stale() {
                                return;
                            }
                            let keyboard = matches!(event, gpui::ClickEvent::Keyboard(_));
                            wall.close_index_overlay(keyboard, window, cx);
                            wall.jump(start);
                        }),
                    ),
                None => button.opacity(theme::DISABLED),
            }
        });
        let panel = div()
            .id("index-panel")
            .debug_selector(|| "index-panel".into())
            .role(gpui::Role::Dialog)
            .aria_label("Jump to letter")
            .track_focus(&self.index_focus)
            .on_key_down(cx.listener(|wall, event: &gpui::KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified() && event.keystroke.key == "escape" {
                    wall.close_index_overlay(true, window, cx);
                    cx.stop_propagation();
                }
            }))
            .p(px(10.))
            .rounded(px(14.))
            .bg(theme::raised())
            .shadow(vec![theme::drop_shadow()])
            .border_1()
            .border_color(theme::line())
            .flex()
            .flex_wrap()
            .gap(px(2.))
            .w(px(9. * 26. + 8. * 2. + 20. + 2.))
            .children(buttons);
        let this = cx.entity().downgrade();
        ritornel_ui::popover(
            WALL_INDEX_ID,
            anchor,
            ritornel_ui::OutsideDismiss::Block(Rc::new(move |window, cx| {
                let _ = this.update(cx, |wall, cx| wall.close_index_overlay(false, window, cx));
            })),
            panel,
            window,
        )
    }

    /// A key pressed while the Library is on screen: letters and digits find
    /// a name, Backspace takes one back, the arrows move the selection,
    /// Return or ⌘↓ opens it, the menu key opens its menu, and Esc puts the
    /// name away, then the selection. Returns whether the wall consumed it.
    pub(crate) fn key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let keys = &event.keystroke;
        let mods = keys.modifiers;
        let plain = !mods.platform && !mods.control && !mods.alt && !mods.function;
        if self.is_stale() {
            return false;
        }
        match keys.key.as_str() {
            "left" | "right" | "up" | "down" if plain => {
                let step = match keys.key.as_str() {
                    "left" => layout::Step::Left,
                    "right" => layout::Step::Right,
                    "up" => layout::Step::Up,
                    _ => layout::Step::Down,
                };
                self.clear_typed();
                self.step(step, window, cx);
                return true;
            }
            "down" if mods.secondary(cx) => {
                self.open_selected(window, cx);
                return true;
            }
            "enter" if plain => {
                self.open_selected(window, cx);
                return true;
            }
            "backspace" if plain && !self.typed.is_empty() => {
                if let Some((at, _)) = self.typed.grapheme_indices(true).next_back() {
                    self.typed.truncate(at);
                }
                if self.typed.trim().is_empty() {
                    self.clear_typed();
                } else {
                    self.ask(window, cx);
                }
                cx.notify();
                return true;
            }
            "escape" => {
                if !self.typed.is_empty() || self.shown.is_some() {
                    self.clear_typed();
                } else if self.selected.is_some() {
                    self.selected = None;
                } else {
                    return false;
                }
                cx.notify();
                return true;
            }
            "f10" if mods.shift => {
                self.menu_selected(window, cx);
                return true;
            }
            _ => {}
        }
        // Characters of a name: letters, digits, combining marks, and a space within one.
        let Some(character) = keys.key_char.as_deref().filter(|_| plain) else {
            return false;
        };
        if !accepts_typed_text(&self.typed, character) {
            return false;
        }
        // A track carries its own credit, not the album artist the server files it under.
        if matches!(
            self.order.key,
            SortKey::Added | SortKey::Plays | SortKey::Album
        ) {
            return true;
        }
        self.typed.push_str(character);
        self.ask(window, cx);
        cx.notify();
        true
    }

    /// What has been typed, at the foot of the wall: the name found, the
    /// part typed in the ink and the rest quieter, or "No match".
    fn lozenge(&self, viewport: f32, rail: f32) -> Option<AnyElement> {
        let (typed, found) = self.shown.as_ref()?;
        let (text, highlights) = match found {
            Some(found) => {
                let text = format!("{}{}{}", found.before, found.typed, found.after);
                let quiet = gpui::HighlightStyle {
                    color: Some(theme::faint().into()),
                    ..Default::default()
                };
                let before = found.before.len();
                let after = before + found.typed.len();
                (
                    text.clone(),
                    vec![(0..before, quiet), (after..text.len(), quiet)],
                )
            }
            None => (
                typed.clone(),
                vec![(
                    0..typed.len(),
                    gpui::HighlightStyle {
                        color: Some(theme::dim().into()),
                        ..Default::default()
                    },
                )],
            ),
        };
        let lozenge = div()
            .max_w(px(520.))
            .px(px(18.))
            .py(px(9.))
            .rounded_full()
            .bg(theme::raised())
            .shadow(vec![theme::drop_shadow()])
            .border_1()
            .border_color(theme::line())
            .flex()
            .items_baseline()
            .text_size(px(15.))
            .line_height(px(20.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::ink())
            .whitespace_nowrap()
            .overflow_hidden()
            .child(
                gpui::StyledText::new(text).with_highlights(
                    highlights
                        .into_iter()
                        .filter(|(range, _)| !range.is_empty()),
                ),
            )
            .when(found.is_none(), |lozenge| {
                lozenge.child(
                    div()
                        .ml(px(10.))
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::faint())
                        .child("No match"),
                )
            });
        Some(
            div()
                .absolute()
                .left_0()
                .right(px(rail))
                .top(px(viewport - 22. - 40.))
                .flex()
                .justify_center()
                .child(lozenge)
                .into_any_element(),
        )
    }

    /// Puts the typed name away; the selection stays.
    fn clear_typed(&mut self) {
        self.asked += 1;
        self.typed.clear();
        self.shown = None;
        self.typing_ends = None;
    }

    /// Asks the server where the name typed is filed, and goes there.
    fn ask(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.typing_ends = Some(cx.spawn(async move |wall, cx| {
            cx.background_executor().timer(TYPING).await;
            let _ = wall.update(cx, |wall, cx| {
                wall.clear_typed();
                cx.notify();
            });
        }));
        let Some(net) = self.net.clone() else {
            return;
        };
        if !self.open {
            return;
        }
        self.asked += 1;
        let asked = self.asked;
        let typed = self.typed.clone();
        let client = Arc::clone(&net.client);
        let asked_epoch = self.epoch;
        let query = self.query();
        let prefix = typed.clone();
        let located = net.rt().spawn(async move {
            for _ in 0..3 {
                let Some(found) = query.locate(&client, Err(prefix.clone())).await? else {
                    return Ok(None);
                };
                let Some(index) = found.index else {
                    return Ok(None);
                };
                let page = query.list(&client, index, 1, false).await?;
                if page.catalog_revision == found.catalog_revision
                    && (!query.live() || page.library_revision == found.library_revision)
                {
                    return Ok(Some((index as usize, page)));
                }
            }
            Ok::<_, ritornel_client::Error>(None)
        });
        cx.spawn(async move |wall, cx| {
            let answer = located.await;
            let _ = wall.update(cx, |wall, cx| {
                if asked != wall.asked || wall.epoch != asked_epoch {
                    return;
                }
                let Ok(Ok(found)) = answer else { return };
                let Some((index, page)) = found else {
                    wall.shown = Some((typed, None));
                    cx.notify();
                    return;
                };
                let rev = page.catalog_revision;
                let Some(row) = page.rows.into_iter().flatten().next() else {
                    return;
                };
                let names = row.names(&wall.order.key);
                let Some(found) = names.iter().find_map(|name| cut(name, &typed)) else {
                    wall.shown = Some((typed, None));
                    cx.notify();
                    return;
                };
                wall.shown = Some((typed, Some(found)));
                wall.selected = Some(Selected {
                    id: row.id(),
                    subject: row.subject(),
                    index,
                    epoch: asked_epoch,
                    revision: rev,
                });
                if wall.query().live() && page.library_revision != wall.library_revision {
                    wall.pending_jump = true;
                    wall.schedule_replace(cx);
                } else if rev == wall.revision {
                    wall.pending_jump = false;
                    wall.jump(index);
                } else {
                    wall.pending_jump = true;
                    wall.heard_library(rev, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Moves the selection a step, or selects the first tile in view when
    /// there is none, scrolling only as far as keeps it in view.
    fn step(&mut self, step: layout::Step, window: &mut Window, cx: &mut Context<Self>) {
        let Some(layout) = self.layout.clone() else {
            return;
        };
        if !self.open {
            return;
        }
        let epoch = self.epoch;
        let viewport = viewport_of(window).1;
        let wall_top = self.top - HEADER;
        let index = match &self.selected {
            // Selected in an older epoch or stale revision: wait until refresh completes.
            Some(selected) if selected.epoch != epoch || selected.revision != self.revision => {
                return;
            }
            Some(selected) => layout.step_from(selected.index, step),
            None => match layout
                .first_in_view(wall_top + STRIP, wall_top + viewport - self.panel_height())
            {
                Some(index) => index,
                None => return,
            },
        };
        self.pending_jump = false;
        self.keep_in_view(index, viewport);
        if self.selected.as_ref().map(|selected| selected.index) != Some(index)
            && let Some(row) = self.entry(index)
        {
            self.selected = Some(Selected {
                id: row.id(),
                subject: row.subject(),
                index,
                epoch,
                revision: self.revision,
            });
        }
        cx.notify();
    }

    /// Scrolls only as far as brings the line of row `index` into view, a
    /// gap clear of the edges; up to the wall's first line brings the page's
    /// top with it.
    fn keep_in_view(&mut self, index: usize, viewport: f32) {
        let viewport = viewport - self.panel_height();
        let Some(layout) = &self.layout else { return };
        let wall_top = self.top - HEADER;
        if let Some(next) = layout.scroll_to_show(index, wall_top, viewport, STRIP, layout::GAP_Y) {
            self.elastic.reset();
            self.top = if next < wall_top && layout.y_of(index) == layout.y_of(0) {
                self.scroll_start()
            } else {
                (HEADER + next).max(self.scroll_start())
            };
            self.note_move();
        }
    }

    /// The selection, brought into view: its row, and where its art is.
    fn reach(&mut self, viewport: f32) -> Option<(Arc<TileRow>, usize, Bounds<Pixels>)> {
        let selected = self.selected.clone()?;
        if !self.open || self.epoch != selected.epoch || selected.revision != self.revision {
            return None;
        }
        let row = self
            .row(selected.index)
            .filter(|row| row.id == selected.id)?;
        self.keep_in_view(selected.index, viewport);
        let art = self.art_bounds(selected.index)?;
        Some((row, selected.index, art))
    }

    /// Opens the selection, as a click on it does, its cover travelling.
    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_stale() {
            return;
        }
        if self.kind == WallKind::Songs {
            return self.song_selected(false, window, cx);
        }
        let viewport = self.viewport;
        if let Some((row, _, art)) = self.reach(viewport) {
            cx.emit(OpenAlbum { row, art });
        }
    }

    /// Opens the selection's context menu, under it.
    fn menu_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_stale() {
            return;
        }
        if self.kind == WallKind::Songs {
            return self.song_selected(true, window, cx);
        }
        let viewport = viewport_of(window).1;
        if let Some((row, _, art)) = self.reach(viewport) {
            let at = gpui::point(art.origin.x + px(20.), art.origin.y + art.size.height);
            crate::menu::record_menu(self, row, at, window, cx);
        }
    }

    /// Called when the server says the catalog may have changed: a refresh
    /// is scheduled at most once a second, keeping the top row where it was
    /// on screen.
    fn heard_library(&mut self, catalog_revision: u64, cx: &mut Context<Self>) {
        self.heard_revision = self.heard_revision.max(catalog_revision);
        if catalog_revision <= self.revision {
            return;
        }
        crate::debug(format_args!("list: catalog revision {catalog_revision}"));
        self.schedule_replace(cx);
    }

    pub(crate) fn seen(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.freshness.shown(shown).is_some() {
            self.schedule_replace(cx);
        } else if !shown && self.replacing.take().is_some() {
            self.opening += 1;
            self.freshness.defer(false);
        }
    }

    fn schedule_replace(&mut self, cx: &mut Context<Self>) {
        // Leaving the wall may cancel a refresh, never its initial open.
        if !self.open || self.freshness.heard(false).is_none() {
            return;
        }
        if self.replacing.is_some() {
            self.replace_again = true;
            return;
        }
        self.schedule_attempt(PAGE_RETRIES, cx);
    }

    fn schedule_attempt(&mut self, retries: u8, cx: &mut Context<Self>) {
        let wait = self.last_replace.map_or(Duration::ZERO, |last| {
            Duration::from_secs(1).saturating_sub(last.elapsed())
        });
        self.replacing = Some(cx.spawn(async move |wall, cx| {
            cx.background_executor().timer(wait).await;
            let _ = wall.update(cx, |wall, cx| wall.replace(retries, cx));
        }));
    }

    /// Refreshes the wall, keeping the top row in place; everything changes at
    /// once when its rows are in.
    fn replace(&mut self, retries: u8, cx: &mut Context<Self>) {
        // This read already covers every event heard during the wait.
        self.replace_again = false;
        self.last_replace = Some(Instant::now());
        let Some(net) = self.net.clone().filter(|_| self.open) else {
            self.replacing = None;
            return;
        };
        if self.held_back() {
            self.replacing = None;
            self.replace_failed = true;
            return;
        }
        self.read_position(net, retries, cx);
    }

    fn layout_for(&self, width: f32, total: usize, sections: &[(String, usize)]) -> Layout {
        layout::layout(
            width,
            total,
            sections,
            self.shape(),
            self.style,
            if self.kind == WallKind::Artists { 1 } else { 2 },
            self.tile_plays(),
        )
    }

    /// Pages intersecting the viewport, including partial grid lines. A shorter
    /// list can bring rows above the anchor into view at the end of the wall.
    fn visible_pages(&self, layout: &Layout, top: f32) -> std::ops::RangeInclusive<usize> {
        let height = self.viewport - self.panel_height();
        let start = top.min(layout.height + FOOT - height).max(-HEADER);
        let first = layout.index_at(start + STRIP) / PAGE;
        let lines = layout.lines_between(start + STRIP, start + height);
        let last = lines
            .last()
            .map_or(first, |line| (line.first + line.count - 1) / PAGE);
        first..=last
    }

    fn replacement_pages(
        &self,
        page: &WallPage,
        anchor: Option<usize>,
        screen: f32,
    ) -> std::ops::RangeInclusive<usize> {
        let Some(old) = self.layout.as_ref().filter(|_| self.open) else {
            let number = anchor.unwrap_or(page.offset as usize) / PAGE;
            return number..=number;
        };
        let layout = self.layout_for(old.width, page.total as usize, &page.sections);
        let top = anchor.map_or(self.top - HEADER, |i| layout.y_of(i) - screen);
        self.visible_pages(&layout, top)
    }

    /// Initial reads, refreshes and restored visits locate the anchor and keyboard target
    /// against the same revision as the list.
    fn read_position(&mut self, net: Arc<Net>, retries: u8, cx: &mut Context<Self>) {
        let (index, anchor, screen) = self
            .anchor()
            .map_or((0, None, 0.), |a| (a.index, Some(a.subject), a.screen));
        let client = Arc::clone(&net.client);
        let now = crate::away::now_ms();
        let rules = self.rules.refreshed(now);
        let query = rules.query(self.kind, self.order.key.clone());
        let live = query.live();
        let nearby = query.clone();
        let refreshing = self.open;
        self.opening += 1;
        let asked = self.opening;
        let heard_at_start = self.heard_revision;
        let library_at_start = self.heard_library_revision;
        let artwork_at_start = self.heard_artwork_revision;
        let moved = self.moved;
        let selected = self.selected.clone();
        let selected_id = selected.as_ref().map(|selected| selected.id);
        let offset = (index / PAGE * PAGE) as u64;
        let replaced = net.rt().spawn(async move {
            for attempt in 0..3 {
                let page = query.list(&client, offset, PAGE as u64, true).await?;
                let mut max_rev = page.catalog_revision;
                let mut position = |loc: Option<Located>| {
                    let Some(loc) = loc else { return Ok(None) };
                    max_rev = max_rev.max(loc.catalog_revision);
                    if loc.catalog_revision != page.catalog_revision
                        || (live && loc.library_revision != page.library_revision)
                    {
                        return Err(());
                    }
                    Ok(loc.index)
                };
                let anchor_at = match anchor {
                    Some(subject) => match position(query.locate(&client, Ok(subject)).await?) {
                        Ok(Some(at)) => Relocated::Found(at),
                        Ok(None) => Relocated::Gone,
                        Err(()) => Relocated::Unsettled,
                    },
                    None => Relocated::Gone,
                };
                let found = match &selected {
                    Some(s) => position(query.locate(&client, Ok(s.subject)).await?),
                    None => Ok(None),
                };
                let drifted = matches!(anchor_at, Relocated::Unsettled) || found.is_err();
                if !drifted || attempt == 2 {
                    return Ok::<_, ritornel_client::Error>((
                        page, anchor_at, found, max_rev, drifted,
                    ));
                }
            }
            unreachable!("bounded loop always returns on attempt == 2")
        });
        cx.spawn(async move |wall, cx| {
            let answer = replaced.await;
            let mut for_hub = hub_unreachable(&answer);
            let mut position = answer.ok().and_then(Result::ok);
            let mut pages = HashMap::new();
            let mut mismatch = None;
            if let Some((page, anchor_at, _, _, drifted)) = &mut position {
                if page.offset == offset {
                    pages.insert(index / PAGE, std::mem::take(&mut page.rows));
                }
                // Recheck the actual viewport after each round trip. A scroll
                // while locating the anchor wins, just as it does at draw time.
                loop {
                    let Ok(Some(mut visible)) = wall.read_with(cx, |w, _| {
                        let at = match *anchor_at {
                            Relocated::Found(at) if w.moved == moved => Some(at as usize),
                            _ => None,
                        };
                        (w.opening == asked).then(|| w.replacement_pages(page, at, screen))
                    }) else {
                        return;
                    };
                    // A long fling can cross many pages during a slow read.
                    pages.retain(|n, _| *n == index / PAGE || visible.contains(n));
                    let Some(number) = visible
                        .find(|n| (n * PAGE) < page.total as usize && !pages.contains_key(n))
                    else {
                        break;
                    };
                    let at = (number * PAGE) as u64;
                    let client = net.client.clone();
                    let query = nearby.clone();
                    let next = net
                        .rt()
                        .spawn(async move { query.list(&client, at, PAGE as u64, false).await })
                        .await;
                    let Ok(Ok(near)) = next else {
                        for_hub = hub_unreachable(&next);
                        position = None;
                        break;
                    };
                    if near.offset != at
                        || near.catalog_revision != page.catalog_revision
                        || (live && near.library_revision != page.library_revision)
                    {
                        // An initial open can show its first page immediately.
                        // During refresh, keep the old rows while retries remain.
                        mismatch = Some(number);
                        *drifted |= !refreshing;
                        break;
                    }
                    pages.insert(number, near.rows);
                }
            }
            let _ = wall.update(cx, |wall, cx| {
                // Asked for a wall, an order or a session since left.
                if wall.opening != asked {
                    return;
                }
                wall.replacing = None;
                if mismatch.is_some() && retries > 0 {
                    wall.schedule_attempt(retries - 1, cx);
                    return;
                }
                if let Some((page, anchor_at, found, max_rev, drifted)) = position {
                    if wall.panel.pending.take().is_some() {
                        wall.top = 0.;
                    }
                    // No row moved: pages out of sight keep theirs until they are near.
                    // Not songs, which show how often each was played.
                    let same = !std::mem::take(&mut wall.new_session)
                        && refreshing
                        && wall.kind != WallKind::Songs
                        && !live
                        && wall.rules == rules
                        && page.catalog_revision == wall.revision
                        && page.total as usize == wall.total;
                    wall.epoch += 1;
                    let epoch = wall.epoch;
                    wall.panel_time = now;
                    wall.rules = rules;
                    wall.total = page.total as usize;
                    wall.sections = page.sections;
                    let used = wall.frame;
                    wall.pages.retain(|_, page| {
                        let Page::Ready { old, .. } = page else {
                            return false;
                        };
                        *old = true;
                        same
                    });
                    wall.pages.extend(pages.into_iter().map(|(number, rows)| {
                        let old = false;
                        (number, Page::Ready { rows, used, old })
                    }));
                    // After repeated drift, publish only the matching pages.
                    // Retrying the same page on the next frame would start over.
                    if let Some(number) = mismatch {
                        wall.fail_page(number, false);
                    }
                    wall.evict_pages();
                    wall.pages_in_flight = 0;
                    // An anchor gone from the list is let go, and so is one the
                    // wall has been moved away from since it was asked. One
                    // found in another revision is kept for the refresh after.
                    wall.pending_anchor = match (anchor_at, anchor) {
                        _ if wall.moved != moved => None,
                        (Relocated::Found(at), Some(subject)) => Some(Anchor {
                            index: at as usize,
                            subject,
                            screen,
                            settled: true,
                        }),
                        (Relocated::Unsettled, Some(subject)) => Some(Anchor {
                            index,
                            subject,
                            screen,
                            settled: false,
                        }),
                        _ => None,
                    };
                    wall.selected = match (wall.selected.take(), found) {
                        (Some(selected), Ok(Some(index))) if Some(selected.id) == selected_id => {
                            Some(Selected {
                                index: index as usize,
                                epoch,
                                revision: page.catalog_revision,
                                ..selected
                            })
                        }
                        (Some(selected), res)
                            if Some(selected.id) != selected_id || res.is_err() =>
                        {
                            if selected.revision != page.catalog_revision {
                                wall.replace_again = true;
                            }
                            Some(Selected { epoch, ..selected })
                        }
                        _ => None,
                    };
                    crate::debug(format_args!("list: refreshed, anchor {anchor_at:?}"));
                    wall.accept_revision(page.catalog_revision);
                    if wall.library_revision != page.library_revision {
                        wall.counts.clear();
                    }
                    wall.library_revision = page.library_revision;
                    if wall.rules.active().next().is_none() {
                        wall.totals.insert(wall.kind, page.total);
                    }
                    wall.count_collections(cx);
                    wall.heard_revision = wall.heard_revision.max(max_rev);
                    wall.reveal_at = None;
                    wall.open = true;
                    if wall.total > 0
                        || wall.kind == WallKind::Songs
                        || wall.rules.active().next().is_some()
                        || wall.totals.contains_key(&WallKind::Songs)
                        || wall.songs_checked
                    {
                        wall.ever_listed = true;
                        cx.emit(WallReady);
                    }
                    wall.counts.values.insert(wall.rules, page.total);
                    wall.count_options(cx);
                    wall.layout = None;
                    // The library changed while it was refreshing.
                    let is_newer =
                        |heard, at_start| heard > at_start && heard > wall.library_revision;
                    if drifted
                        || (wall.tracks_changes()
                            && is_newer(wall.heard_library_revision, library_at_start))
                        || is_newer(wall.heard_artwork_revision, artwork_at_start)
                        || (wall.heard_revision > wall.revision
                            && wall.heard_revision > heard_at_start)
                    {
                        wall.replace_again = true;
                    }
                    wall.retrying = None;
                    wall.failures = 0;
                    if !wall.replace_again
                        && wall.kind == WallKind::Artists
                        && let Some(artist) = wall.reveal.take()
                    {
                        wall.locate(artist, cx);
                    }
                } else if !wall.open {
                    wall.failed = true;
                    wall.failed_for_hub = for_hub;
                    cx.emit(WallReady);
                    // If the hub returned before its error arrived, there
                    // will be no further notification to resume the read.
                    if for_hub && !wall.hub_away() {
                        wall.try_again_soon(cx);
                    }
                } else {
                    wall.replace_again = false;
                    wall.replace_failed = true;
                    wall.wait_to_retry(cx);
                }
                if std::mem::take(&mut wall.replace_again) {
                    wall.schedule_replace(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the wall again in a moment, if it has still not been read.
    fn try_again_soon(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            this.update(cx, |wall, cx| {
                if wall.failed {
                    wall.try_again(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Opens the wall again, as "Try again" does.
    pub(crate) fn try_again(&mut self, cx: &mut Context<Self>) {
        self.failed = false;
        self.open(cx);
        cx.notify();
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else { return };
        // Away, the hub is not asked: the wall says why in its place, and
        // is opened when the hub is back.
        if self.hub_away() {
            self.failed = true;
            self.failed_for_hub = true;
            cx.emit(WallReady);
            cx.notify();
            return;
        }
        if self.kind == WallKind::Artists
            && !self.listening_supported()
            && !self.panel.lists.is_empty()
        {
            self.order = BY_NAME;
            self.filters_open = false;
            self.drop_filter_search(cx);
        }
        if self.unsupported_rules() && !self.panel.lists.is_empty() {
            self.failed = true;
            self.failed_for_hub = false;
            cx.emit(WallReady);
            cx.notify();
            return;
        }
        self.read_position(net, 0, cx);
    }

    pub(crate) fn row(&mut self, index: usize) -> Option<Arc<TileRow>> {
        match self.entry(index)? {
            Row::Tile(t) => Some(t),
            Row::Song(_) => None,
        }
    }

    fn entry(&mut self, index: usize) -> Option<Row> {
        match self.pages.get_mut(&(index / PAGE)) {
            Some(Page::Ready { rows, used, .. }) => {
                *used = self.frame;
                rows.get(index % PAGE).cloned().flatten()
            }
            _ => None,
        }
    }

    fn fetch_page(&mut self, page: usize, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else {
            return;
        };
        if !self.open || !self.freshness.is_shown() || self.held_back() {
            return;
        }
        // Keep scrolling responsive, but leave speculative reads for the new list.
        if self.replacing.is_some()
            && !self.layout.as_ref().is_some_and(|layout| {
                self.visible_pages(layout, self.top - HEADER)
                    .contains(&page)
            })
        {
            return;
        }
        match self.pages.get_mut(&page) {
            Some(Page::Ready { old, .. }) => *old = false,
            _ => drop(self.pages.insert(page, Page::Loading)),
        }
        self.pages_in_flight += 1;
        let asked_epoch = self.epoch;
        let asked_revision = self.revision;
        let query = self.query();
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move {
            query
                .list(&client, (page * PAGE) as u64, PAGE as u64, false)
                .await
        });
        cx.spawn(async move |this, cx| {
            let answer = read.await;
            this.update(cx, |wall, cx| {
                // An answer for a wall, sort, or refresh since left.
                if wall.epoch != asked_epoch {
                    return;
                }
                wall.pages_in_flight = wall.pages_in_flight.saturating_sub(1);
                match answer {
                    Ok(Ok(fetched)) => {
                        if (wall.query().live()
                            && fetched.library_revision != wall.library_revision)
                            || fetched.catalog_revision != asked_revision
                            || wall.revision > asked_revision
                        {
                            // Catalog moved to a newer revision: discard stale page
                            // and trigger a full refresh so totals and pages align.
                            // Do not request the same mismatched page every frame
                            // while the replacement is still pending.
                            wall.fail_page(page, false);
                            wall.heard_revision = wall.heard_revision.max(fetched.catalog_revision);
                            if wall.replacing.is_none() {
                                wall.schedule_replace(cx);
                            }
                        } else {
                            let frame = wall.frame;
                            wall.pages.insert(
                                page,
                                Page::Ready {
                                    rows: fetched.rows,
                                    used: frame,
                                    old: false,
                                },
                            );
                        }
                        wall.failures = 0;
                        wall.evict_pages();
                    }
                    // Any failure, the hub's absence among them: the page waits,
                    // and so does every other read.
                    _ => {
                        wall.fail_page(page, true);
                        wall.wait_to_retry(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// A page could not be read. Rows it holds stay, to be read `again` or not.
    fn fail_page(&mut self, page: usize, again: bool) {
        match self.pages.get_mut(&page) {
            Some(Page::Ready { old, .. }) => *old = again,
            _ => drop(self.pages.insert(page, Page::Failed)),
        }
    }

    fn evict_pages(&mut self) {
        if self.pages.len() <= KEEP_PAGES {
            return;
        }
        let mut old: Vec<(u64, usize)> = self
            .pages
            .iter()
            .filter_map(|(page, held)| match held {
                Page::Ready { used, .. } => Some((*used, *page)),
                Page::Loading | Page::Failed => None,
            })
            .collect();
        old.sort_unstable();
        let extra = self.pages.len() - KEEP_PAGES;
        for (_, page) in old.into_iter().take(extra) {
            self.pages.remove(&page);
        }
    }

    /// The height of the page: header, wall and foot.
    fn content_height(&self) -> f32 {
        self.panel_height()
            + HEADER
            + self.layout.as_ref().map_or(0., |layout| layout.height)
            + FOOT
    }

    /// Scrolls the wall as WebKit scrolls a page: a touchpad's scroll may
    /// stretch it past either end.
    pub(crate) fn scroll_by(
        &mut self,
        wheel: crate::elastic::Wheel,
        phase: TouchPhase,
        viewport: f32,
        now: Instant,
    ) {
        let start = self.scroll_start();
        let max = (self.content_height() - start - viewport).max(0.);
        let before = self.top;
        let mut offset = (before - start).max(0.);
        self.elastic.scroll(&mut offset, wheel, max);
        self.top = start + offset;
        if self.top != before {
            self.note_move();
        }
        self.motion.event(self.top - before, phase, now);
    }

    /// What is wanted, most wanted first: where the flick will rest, what
    /// is in view, the way between and a screen past it, and half a screen
    /// behind. `visible` keeps on-screen tiles outside the look-ahead
    /// working-set cap, and `reverse` walks lines bottom-to-top so tiles
    /// nearer the leading edge are requested and touched first.
    fn regions(&self, viewport: f32, now: Instant) -> Vec<Region> {
        let start = self.scroll_start();
        let max = (self.content_height() - viewport).max(start);
        let velocity = self.motion.velocity(now);
        let throw = self.motion.throw(now);
        let rest = (self.top + throw).clamp(start, max);
        let up = velocity < 0.;
        let mut regions = Vec::with_capacity(4);
        let has_rest = velocity.abs() > 600. && (rest - self.top).abs() > viewport * 0.5;
        if has_rest {
            regions.push(Region {
                from: rest,
                to: rest + viewport,
                visible: false,
                reverse: up,
            });
        }
        // What is in view, leading edge first, as it stays longest; but not
        // above 6,000 points a second, when a screen passes in a sixth of
        // one. (Measured both ways under the fling: no difference beyond
        // the noise, so the plainer rule.)
        if velocity.abs() <= 6000. || !has_rest {
            regions.push(Region {
                from: self.top,
                to: self.top + viewport,
                visible: true,
                reverse: velocity > 0.,
            });
        }
        // Everything from the viewport's leading edge to a screen past rest,
        // plus half a screen behind.
        if up {
            regions.push(Region {
                from: rest - viewport,
                to: self.top,
                visible: false,
                reverse: true,
            });
            regions.push(Region {
                from: self.top + viewport,
                to: self.top + viewport * 1.5,
                visible: false,
                reverse: false,
            });
        } else {
            regions.push(Region {
                from: self.top + viewport,
                to: rest + viewport * 2.,
                visible: false,
                reverse: false,
            });
            regions.push(Region {
                from: self.top - viewport * 0.5,
                to: self.top,
                visible: false,
                reverse: true,
            });
        }
        regions
    }

    fn plan(&mut self, viewport: f32, px: u32, scale: f32, now: Instant, cx: &mut Context<Self>) {
        let Some(layout) = self.layout.clone() else {
            return;
        };
        let regions = self.regions(viewport, now);
        let header = HEADER + self.panel_height();
        let capacity = (self.covers_capacity(px) * 4 / 5).max(32);
        let mut ids = Vec::new();
        let mut wanted = HashSet::new();
        let mut pages = Vec::new();
        for region in regions {
            let mut lines = layout.lines_between(region.from - header, region.to - header);
            if region.reverse {
                lines.reverse();
            }
            // Nearest the start of the region first, in the direction it is read.
            for line in &lines {
                for page in [line.first / PAGE, (line.first + line.count - 1) / PAGE] {
                    if !pages.contains(&page) {
                        pages.push(page);
                    }
                }
                if self.kind == WallKind::Songs {
                    continue;
                }
                for index in line.first..line.first + line.count {
                    if !region.visible && wanted.len() >= capacity {
                        break;
                    }
                    let Some(row) = self.row(index) else { continue };
                    let Some(art) = row.art else { continue };
                    if self.covers.missing.contains(&(art, px)) || !wanted.insert(art) {
                        continue;
                    }
                    // At rest too: one let go while still wanted comes straight
                    // back, and each that comes draws the window again.
                    if !self.covers.touch(art, px, self.frame) {
                        ids.push(art);
                    }
                }
            }
        }
        // Return and the arrow keys still address a selection scrolled out of view.
        if let Some(selected) = &self.selected {
            pages.push(selected.index / PAGE);
        }
        let here = pages.first().copied().unwrap_or(0);
        for page in pages {
            if self.pages_in_flight >= PAGES_IN_FLIGHT {
                break;
            }
            let is_read = match self.pages.get(&page) {
                Some(Page::Ready { old, .. }) => !old,
                held => held.is_some(),
            };
            if page * PAGE < self.total && !is_read {
                self.fetch_page(page, cx);
            }
        }
        // Then every other page, nearest first, while there is little nearer to
        // read: a tile whose row is read can show its colour the moment it is
        // in view. Two at a time keep a slow link busy, and are all that what
        // is asked for next (an artist's page, a cover) waits behind.
        for _ in self.pages_in_flight..FAR_PAGES_IN_FLIGHT {
            if self.kind != WallKind::Songs
                && self.pages.len() < KEEP_PAGES
                && let Some(page) = (0..self.total.div_ceil(PAGE))
                    .filter(|page| !self.pages.contains_key(page))
                    .min_by_key(|page| page.abs_diff(here))
            {
                self.fetch_page(page, cx);
            }
        }
        let wants = Wants {
            grid_px: (Style::Grid.max_side() * scale).ceil() as u32,
            ids,
            px,
            missing_epoch: self.covers.missing_epoch,
        };
        if let Some(sender) = &self.wants
            && **sender.borrow() != wants
        {
            sender.send_replace(Arc::new(wants));
        }
    }

    fn covers_capacity(&self, px: u32) -> usize {
        let each = (px as usize).pow(2) * 4;
        (cover_budget() / each.max(1)).clamp(64, 1200)
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.fling.is_some() || self.panel.pending.is_some() {
            return;
        }
        let viewport = viewport_of(window).1;
        let wheel = crate::elastic::wheel(event);
        crate::debug(format_args!(
            "scroll: {:.1} (unaccelerated {:.1}), {:?}/{:?}, stretch {}",
            wheel.dy,
            wheel.unaccelerated_dy,
            wheel.phase,
            wheel.momentum,
            self.elastic.shown()
        ));
        self.scroll_by(wheel, event.touch_phase, viewport, Instant::now());
        cx.notify();
    }
}

/// A vertical strip of the wall that `Wall::plan` walks for pages and covers.
struct Region {
    from: f32,
    to: f32,
    /// Visible tiles bypass the look-ahead working-set cap.
    visible: bool,
    /// Walk lines bottom-to-top so tiles nearer the leading edge come first.
    reverse: bool,
}

fn artist_rows(artists: Vec<ArtistRow>) -> Vec<Option<Row>> {
    artists
        .into_iter()
        .map(|artist| {
            let name = artist
                .name
                .clone()
                .unwrap_or_else(|| "Unknown artist".to_owned());
            let sub = WallKind::Albums.count(artist.album_count as usize);
            let mut filed = name.trim_start();
            for art in ["the ", "a ", "an "] {
                if filed
                    .get(..art.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(art))
                {
                    filed = &filed[art.len()..];
                    break;
                }
            }
            let initial = filed
                .chars()
                .find(|c| c.is_alphanumeric())
                .map_or_else(|| "?".to_owned(), |c| c.to_uppercase().collect());
            let soft_name = format!("{name}{sub}");
            Some(Row::Tile(Arc::new(TileRow {
                subject: Subject::Artist(artist.artist_id.into()),
                shown_release_id: None,
                id: artist.artist_id.into(),
                title: name.clone().into(),
                artist: sub.into(),
                names: (artist.name, artist.sort_name),
                initial: initial.into(),
                round: true,
                art: artist.image_id.map(Into::into),
                soft: theme::soft(&soft_name),
                no_cover: artist.image_id.is_none().then_some(soft_name),
                artist_id: Some(artist.artist_id.into()),
                plays: artist.play_count,
                year: None,
            })))
        })
        .collect()
}

pub(crate) const TITLE_BAR: f32 = 52.;
pub(crate) const PLAYER_BAR: f32 = 76.;

/// The page area: its width, and its height between the bars.
pub(crate) fn viewport_of(window: &Window) -> (f32, f32) {
    let size = window.viewport_size();
    (
        f32::from(size.width),
        (f32::from(size.height) - TITLE_BAR - PLAYER_BAR).max(100.),
    )
}

/// The margins of a wall: 40 points, or what centres a wall of 2,000.
pub(crate) fn gutter(width: f32) -> f32 {
    ((width - 2000.) / 2.).round().max(40.)
}

impl Render for Wall {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_wall(window, cx)
    }
}

impl Wall {
    /// Closes the A–Z letter jump overlay if open. Called both from blank
    /// wall renders and when `Shell` unmounts the wall behind a waiting screen.
    pub(crate) fn close_index(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.index_anchor.take().is_some()
            || ritornel_ui::OverlayHost::is_active(WALL_INDEX_ID, window, cx)
        {
            ritornel_ui::OverlayHost::close(WALL_INDEX_ID, true, window, cx);
        }
    }

    fn render_wall(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let started = crate::moves::now();
        self.frame += 1;
        self.animate_panel(started, window, cx);
        crate::waits::frame("wall");
        let (window_width, viewport) = viewport_of(window);
        // With Up next moving the page over, the wall is laid out in the
        // room left of the card.
        let rail = crate::upnext::rail(cx);
        let width = window_width - rail;
        let header = HEADER + self.panel_height();
        let strip = self.strip();
        self.viewport = viewport;
        let scale = window.scale_factor();
        let px_size = (self.style.max_side() * scale).ceil() as u32;

        // Filtered-empty or loose-songs walls keep their live collection
        // header so the listener can clear filters or switch to Songs.
        if let Some(blank) = self.blank(cx) {
            self.close_index(window, cx);
            let header = header - self.scroll_start();
            return div()
                .id("wall")
                .role(gpui::Role::Main)
                .aria_label("Library")
                .relative()
                .size_full()
                .overflow_hidden()
                .child(self.header(width, rail, 0., cx))
                .child(
                    div()
                        .absolute()
                        .top(px(header))
                        .left_0()
                        .right_0()
                        .child(blank.render((viewport - header).max(0.))),
                )
                .into_any_element();
        }

        // The measure's fling moves the wall as momentum would.
        let max = (self.content_height() - viewport).max(0.);
        if let Some(fling) = &mut self.fling
            && let Some((dy, phase)) = fling.step_at(started, self.top, max)
        {
            if let Some(last) = self.stats.last {
                let dt = started.duration_since(last).as_secs_f32();
                if dy != 0. && dt > 0. {
                    self.stats.speeds.push(dy.abs() / dt);
                }
            }
            self.scroll_by(crate::elastic::Wheel::plain(dy), phase, viewport, started);
        }

        let gutter = gutter(width);
        self.gutter = gutter;
        let wall_width = width - 2. * gutter;
        let relayout = match &self.layout {
            None => true,
            Some(layout) => {
                layout.width != wall_width
                    || layout.shape != self.shape()
                    || layout.style != self.style
                    || layout.plays != self.tile_plays()
            }
        };
        if relayout && self.total > 0 {
            let next = self.layout_for(wall_width, self.total, &self.sections);
            // A resize keeps the row at the top where it was on screen.
            if let Some(before) = &self.layout
                && self.top + STRIP > HEADER
            {
                let keep = before.index_at(self.top + STRIP - HEADER);
                let offset = before.y_of(keep) - (self.top - HEADER);
                self.top = HEADER + next.y_of(keep) - offset;
            }
            self.layout = Some(next);
            // After a replacement, the anchor row back where it was on screen.
            if let Some(anchor) = self.pending_anchor.filter(|anchor| anchor.settled)
                && let Some(layout) = &self.layout
            {
                self.pending_anchor = None;
                self.top = (HEADER + layout.y_of(anchor.index) - anchor.screen).max(0.);
            }
            if self.pending_jump
                && let Some(selected) = self
                    .selected
                    .as_ref()
                    .filter(|s| s.epoch == self.epoch && s.revision == self.revision)
            {
                self.pending_jump = false;
                self.jump(selected.index);
            }
        }
        // Up from an artist's page, centre their tile on screen.
        if let (Some(index), Some(layout)) = (self.reveal_at, &self.layout) {
            self.reveal_at = None;
            self.reveal = None;
            crate::debug(format_args!("wall: revealing row {index}"));
            let under = strip + ((viewport - strip - layout.pitch) / 2.).max(0.);
            self.top = header + layout.y_of(index) - under;
            self.elastic.reset();
            self.note_move();
        }
        let max = (self.content_height() - viewport).max(0.);
        if self.open {
            let start = self.scroll_start();
            self.top = self.top.clamp(start, max.max(start));
        }

        if self.open {
            self.plan(viewport, px_size, scale, started, cx);
        }
        theme::flush_soft(window, cx);
        // Three seconds at rest, the covers held come down to about two
        // screens, or to what `plan` wants where that is more.
        if !self.motion.moving(started, Duration::from_secs(3)) && self.fling.is_none() {
            let screen = self.layout.as_ref().map_or(1., |layout| {
                (viewport / layout.pitch + 1.) * layout.columns as f32
            });
            let keep = (screen * 2.) as usize * (px_size as usize).pow(2) * 4;
            let frame = self.frame;
            self.covers.trim(frame, keep, window, cx);
            theme::trim_soft(window, cx);
        } else {
            // A frame once the rest has begun, to trim then.
            self.wake_in(|w| &mut w.trim_wake, Duration::from_millis(3100), cx);
        }

        let mut children: Vec<AnyElement> = Vec::new();
        let marked = crate::menu::marked(window, cx);
        // Where the wall is drawn: past either end while it is stretched.
        if self.elastic.step(started) {
            window.request_animation_frame();
        }
        let top = self.top + self.elastic.shown();

        let mut tiles_in_view = 0usize;
        let mut covers_shown = 0usize;
        let mut fading = false;
        let mut in_view = HashSet::new();
        let mut seen = HashSet::new();
        if let Some(layout) = self.layout.clone() {
            let side = layout.side;
            let wall_top = top - header;
            let lines = layout.lines_between(wall_top - layout.pitch * 0.5, wall_top + viewport);
            let moving = self.motion.moving(started, SCROLL_HOLD);
            let ink = match letter_ink(&self.motion, started, layout.shape) {
                Hold::Idle => 0.,
                Hold::Holding(remaining) => {
                    if self.fling.is_none() {
                        self.wake_in(
                            |w| &mut w.scroll_wake,
                            remaining + Duration::from_millis(1),
                            cx,
                        );
                    }
                    1.
                }
                Hold::Fading(level) => {
                    window.request_animation_frame();
                    level
                }
            };
            let here_ring = match self.here {
                Some((id, at)) => {
                    let elapsed = started.saturating_duration_since(at);
                    if elapsed >= HERE_TOTAL {
                        self.here = None;
                        self.here_wake = None;
                        None
                    } else if elapsed < HERE_HOLD {
                        self.wake_in(
                            |w| &mut w.here_wake,
                            HERE_HOLD - elapsed + Duration::from_millis(1),
                            cx,
                        );
                        Some((id, 1.))
                    } else {
                        let fade = ((elapsed.as_secs_f32() / 2.2 - 0.55) / 0.45).min(1.);
                        let alpha = 1. - crate::shell::bezier(0., 0., 0.58, 1., fade);
                        if alpha > 0. {
                            window.request_animation_frame();
                        }
                        Some((id, alpha))
                    }
                }
                None => None,
            };
            let settling = match self.settling {
                Some((id, at)) => {
                    let t = (started.saturating_duration_since(at).as_secs_f32() / 0.6).min(1.);
                    if t >= 1. {
                        self.settling = None;
                        None
                    } else {
                        let grow = 1.06 - 0.06 * crate::shell::bezier(0.2, 0.7, 0.2, 1., t);
                        if grow > 1. {
                            window.request_animation_frame();
                        }
                        Some((id, grow))
                    }
                }
                None => None,
            };
            // What stands over each group: in the lettered shape the large
            // letter in its lane, held below the compact header while its
            // tiles pass; otherwise a heading over its tiles, a small
            // letter's or a stretch of time's, that scrolls away with them.
            let shown_from = layout
                .groups
                .partition_point(|group| group.top + group.height < wall_top + strip);
            for group in layout
                .groups
                .iter()
                .skip(shown_from)
                .take_while(|group| group.top <= wall_top + viewport)
            {
                let group_top = header + group.top - top;
                let label = group.label.clone();
                match layout.shape {
                    Shape::List | Shape::Plain => {}
                    Shape::Lettered => {
                        let y = (group_top - 6.)
                            .max(strip + 16.)
                            .min(group_top + group.height - 48.);
                        let color = theme::mix(theme::faint(), theme::ink(), ink);
                        children.push(
                            div()
                                .id(SharedString::from(format!("letter-{}", group.start)))
                                .rounded(px(6.))
                                .keyboard_button(format!("Jump to {label}"), theme::focus_ring())
                                .tab_index(1)
                                .tab_stop(self.open && y >= strip)
                                .absolute()
                                .left(px(gutter))
                                .top(px(y))
                                .cursor_pointer()
                                .active(theme::pressed)
                                .on_click(cx.listener(move |wall, _, window, cx| {
                                    let origin = wall
                                        .origin
                                        .get()
                                        .map_or_else(gpui::Point::default, |b| b.origin);
                                    let bounds = Bounds::new(
                                        gpui::point(origin.x + px(gutter), origin.y + px(y)),
                                        gpui::size(px(40.), px(48.)),
                                    );
                                    wall.open_index(
                                        ritornel_ui::OverlayAnchor::Bounds {
                                            bounds,
                                            placement: ritornel_ui::AnchorPlacement::BelowStart,
                                            gap: 6.,
                                        },
                                        window,
                                        cx,
                                    );
                                }))
                                .font_family(DISPLAY_FONT)
                                .child(crate::tracked::tracked(
                                    label,
                                    40.,
                                    48.,
                                    FontWeight::MEDIUM,
                                    color,
                                    -0.02,
                                ))
                                .into_any_element(),
                        );
                    }
                    Shape::Headed => {
                        let letter_top = group_top + 6.;
                        children.push(
                            div()
                                .id(SharedString::from(format!("letter-{}", group.start)))
                                .rounded(px(6.))
                                .keyboard_button(format!("Jump to {label}"), theme::focus_ring())
                                .tab_index(1)
                                .tab_stop(self.open && letter_top >= strip)
                                .absolute()
                                .left(px(gutter))
                                .top(px(letter_top))
                                .h(px(22.))
                                .text_color(theme::dim())
                                .hover(theme::hovered_ink)
                                .active(theme::pressed)
                                .cursor_pointer()
                                .on_click(cx.listener(move |wall, _, window, cx| {
                                    let origin = wall
                                        .origin
                                        .get()
                                        .map_or_else(gpui::Point::default, |b| b.origin);
                                    let bounds = Bounds::new(
                                        gpui::point(
                                            origin.x + px(gutter),
                                            origin.y + px(letter_top),
                                        ),
                                        gpui::size(px(40.), px(22.)),
                                    );
                                    wall.open_index(
                                        ritornel_ui::OverlayAnchor::Bounds {
                                            bounds,
                                            placement: ritornel_ui::AnchorPlacement::BelowStart,
                                            gap: 6.,
                                        },
                                        window,
                                        cx,
                                    );
                                }))
                                .font_family(DISPLAY_FONT)
                                .child(crate::tracked::tracked(
                                    label,
                                    16.,
                                    22.,
                                    FontWeight::SEMIBOLD,
                                    theme::dim(),
                                    -0.01,
                                ))
                                .into_any_element(),
                        );
                    }
                    Shape::Dated => {
                        children.push(
                            div()
                                .absolute()
                                .left(px(gutter))
                                .top(px(group_top + 12.))
                                .font_family(DISPLAY_FONT)
                                .child(theme::text::GROUP_HEADING.tracked(label, theme::ink()))
                                .into_any_element(),
                        );
                    }
                }
            }
            let _ = moving;
            for line in &lines {
                let y = header + line.y - top;
                let visible = y + layout.row_height > strip && y < viewport;
                for index in line.first..line.first + line.count {
                    if self.kind == WallKind::Songs {
                        if visible {
                            match self.entry(index) {
                                Some(Row::Song(song)) => children.push(self.song_row(
                                    song,
                                    index,
                                    layout.width,
                                    y,
                                    marked.as_ref(),
                                    cx,
                                )),
                                _ => children.push(
                                    div()
                                        .absolute()
                                        .top(px(y))
                                        .left(px(gutter))
                                        .child(songs::unread(index, layout.width, self.style))
                                        .into_any_element(),
                                ),
                            }
                        }
                        continue;
                    }
                    let (x, _) = layout.tile_origin(line, index);
                    let row = self.row(index);
                    if visible {
                        tiles_in_view += 1;
                        seen.insert(index);
                    }
                    let entered = visible && !self.seen.contains(&index);
                    let mut shown = false;
                    let element = match &row {
                        None if self.style.list() => songs::unread(index, layout.width, self.style),
                        None => placeholder(index, side).into_any_element(),
                        Some(row) => {
                            let cover = row.art.and_then(|art| {
                                if visible {
                                    in_view.insert(art);
                                }
                                self.covers.get(art, px_size, self.frame).map(|ready| {
                                    let opacity = if ready.fades {
                                        (started.duration_since(ready.arrived).as_secs_f32()
                                            / covers::FADE.as_secs_f32())
                                        .min(1.)
                                    } else {
                                        1.
                                    };
                                    (ready.image.clone(), opacity)
                                })
                            });
                            if visible && let Some(art) = row.art {
                                crate::waits::drawn("wall", art, px_size, cover.is_some());
                            }
                            if let Some((_, opacity)) = &cover {
                                if *opacity < 1. {
                                    fading = true;
                                } else {
                                    shown = true;
                                }
                            }
                            let ground = row
                                .art
                                .and_then(|art| self.covers.colors.get(&art).copied())
                                .map_or(row.soft, theme::ground);
                            let selected = self.selected.as_ref().map(|s| s.subject);
                            let ring =
                                ring_opacity(row.subject, self.menu_open, selected, here_ring);
                            let away = self.away == Some(row.subject);
                            let grow = settling
                                .filter(|(id, _)| *id == row.id)
                                .map_or(1., |(_, scale)| scale);
                            tile(
                                &layout,
                                index,
                                row,
                                ground,
                                cover,
                                selected == Some(row.subject),
                                ring,
                                grow,
                                away,
                                window,
                                cx,
                            )
                            .into_any_element()
                        }
                    };
                    if visible && shown {
                        covers_shown += 1;
                    }
                    if entered {
                        self.stats.entered += 1;
                        if !shown {
                            self.stats.entered_unfinished += 1;
                        }
                    }
                    children.push(
                        div()
                            .absolute()
                            .left(px(gutter + x))
                            .top(px(y))
                            .w(px(if self.style.list() {
                                layout.width
                            } else {
                                side
                            }))
                            .child(element)
                            .into_any_element(),
                    );
                }
            }
            // A thin bar while the wall moves, as the system's overlay scroller has it.
            if moving || self.fling.is_some() {
                let minimum = self.scroll_start();
                let total = self.content_height() - minimum;
                let start = header_height(top.max(minimum)) + self.panel_height() + 4.;
                let track = (viewport - start - 4.).max(0.);
                let length = (viewport / total * track).max(36.);
                let at = start + (top - minimum) / (total - viewport).max(1.) * (track - length);
                children.push(
                    div()
                        .absolute()
                        .right(px(3.))
                        .top(px(at))
                        .w(px(6.))
                        .h(px(length))
                        .rounded(px(3.))
                        .bg(theme::fill2())
                        .into_any_element(),
                );
            }
        }
        if let Some(veil) = self.result_transition() {
            children.push(veil);
        }
        // Only the part below the header can paint or answer input. GPUI snaps
        // the 1 pt hairline border via `round_half_toward_zero(scale).max(1.)`,
        // which is `(scale - 0.5).ceil().max(1.)` device pixels.
        let hairline = (scale - 0.5).ceil().max(1.);
        let mask = (((header_height(top.max(self.scroll_start())) + self.panel_height()) * scale)
            .ceil()
            + hairline)
            / scale;
        let scrolled = div()
            .debug_selector(|| "wall-scrolled".into())
            .absolute()
            .inset_0()
            .top(px(mask))
            .overflow_hidden()
            .child(div().absolute().inset_0().top(px(-mask)).children(children))
            .into_any_element();
        let mut children = vec![scrolled, self.header(width, rail, top, cx)];
        if let Some(lozenge) = self.lozenge(viewport, rail) {
            children.push(lozenge);
        }
        if self.index_anchor.is_none()
            && ritornel_ui::OverlayHost::is_active(WALL_INDEX_ID, window, cx)
        {
            ritornel_ui::OverlayHost::close(WALL_INDEX_ID, true, window, cx);
        }
        if let Some(anchor) = self.index_anchor {
            children.push(self.index(anchor, window, cx));
        }
        if fading {
            window.request_animation_frame();
        }
        self.in_view = in_view;
        self.seen = seen;

        // The measure: frame times, and what was on screen.
        let painted = Rc::new(Cell::new(None));
        if self.fling.is_some() {
            self.stats.frame(started, tiles_in_view, covers_shown);
            window.request_animation_frame();
            let mark = Rc::clone(&painted);
            children.push(
                canvas(
                    |_, _, _| {},
                    move |_, _, _, _| mark.set(Some(Instant::now())),
                )
                .size_0()
                .into_any_element(),
            );
            self.stats.pending_paint = Some((started, painted));
        }
        if self.fling.as_ref().is_some_and(Fling::done) {
            self.finish(window, cx);
        }

        div()
            .id("wall")
            .role(gpui::Role::Main)
            .aria_label("Library")
            .relative()
            .size_full()
            .overflow_hidden()
            .on_scroll(cx.listener(Self::on_scroll))
            // A press anywhere on the page clears the selection unless the
            // selected tile stops propagation.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|wall, _, _, cx| {
                    if !wall.is_stale() && wall.selected.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(ritornel_ui::capture_bounds(Rc::clone(&self.origin)))
            .children(children)
            .into_any_element()
    }
}

impl Wall {
    /// Schedules one wake after `after` in `slot` if none is already pending.
    fn wake_in(
        &mut self,
        slot: fn(&mut Self) -> &mut Option<gpui::Task<()>>,
        after: Duration,
        cx: &mut Context<Self>,
    ) {
        if slot(self).is_some() {
            return;
        }
        *slot(self) = Some(cx.spawn(async move |wall, cx| {
            cx.background_executor().timer(after).await;
            let _ = wall.update(cx, |wall, cx| {
                *slot(wall) = None;
                cx.notify();
            });
        }));
    }

    fn finish(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(fling) = self.fling.take() {
            self.stats.flicks = fling.speeds();
        }
        let loader = self.loader.lock().map(|counts| *counts).unwrap_or_default();
        if let Some(fling) = &self.fling {
            let _ = fling;
        }
        self.stats.report(&self.covers, loader);
        if !self.stats.stay {
            cx.quit();
        }
    }

    /// Sets the measure's fling going.
    pub(crate) fn start_fling(&mut self, fling: Fling) {
        let (out, label, stay) = (
            self.stats.out.take(),
            std::mem::take(&mut self.stats.label),
            self.stats.stay,
        );
        self.stats = Stats {
            out,
            label,
            stay,
            ..Stats::default()
        };
        self.fling = Some(fling);
    }
}

/// Whether a read failed because the satellite's hub did not answer.
fn hub_unreachable<T>(
    answer: &Result<Result<T, ritornel_client::Error>, tokio::task::JoinError>,
) -> bool {
    matches!(
        answer,
        Ok(Err(ritornel_client::Error::Call(error)))
            if error.reason() == Some(ErrorReason::HubUnreachable)
    )
}

/// How long the overlay scrollbar and full letter ink hold after scrolling.
const SCROLL_HOLD: Duration = Duration::from_millis(450);
/// When the letter ink fade completes after scrolling stops.
const LETTER_FADE_END: Duration = Duration::from_millis(1150);
/// Static hold and total lifetime of the back-navigation accent ring (`here`).
const HERE_HOLD: Duration = Duration::from_millis(1210);
const HERE_TOTAL: Duration = Duration::from_millis(2200);

/// State of a hold-then-fade post-scroll transition.
enum Hold {
    Idle,
    Holding(Duration),
    Fading(f32),
}

/// The letter's ink: faint at rest, full while the wall moves (held statically
/// via a one-shot timer instead of spinning animation frames), fading back over
/// 0.7 s on `Shape::Lettered` once the hold ends.
fn letter_ink(motion: &Motion, now: Instant, shape: Shape) -> Hold {
    let Some(at) = motion.moved_at else {
        return Hold::Idle;
    };
    let since = now.saturating_duration_since(at);
    if since < SCROLL_HOLD {
        Hold::Holding(SCROLL_HOLD - since)
    } else if shape == Shape::Lettered && since < LETTER_FADE_END {
        Hold::Fading(1. - (since.as_secs_f32() - 0.45) / 0.7)
    } else {
        Hold::Idle
    }
}

impl Wall {
    /// What the page says instead of the wall when disconnected or empty.
    fn blank(&self, cx: &mut Context<Self>) -> Option<Blank> {
        let Some(net) = &self.net else {
            if self.is_stale() && Self::brief_reconnect(self.link.read(cx)) {
                return None;
            }
            return Some(Blank::new("", ""));
        };
        if !net.holds {
            return Some(Blank::new("", ""));
        }
        // A wall the hub's absence kept from being read says that, and
        // reads itself again when the hub is back: there is nothing to do.
        if self.failed
            && let Some(away) = crate::away::away(net)
        {
            let (title, text) = away.blank();
            return Some(Blank::new(title, text));
        }
        if self.failed && self.unsupported_rules() {
            let mut blank = Blank::new(
                "A newer hub is needed for these filters.",
                "Clear the filters to browse this collection.",
            );
            let wall = cx.entity().downgrade();
            blank.button = Some((
                "Clear filters".into(),
                Box::new(move |_, _, cx| {
                    let _ = wall.update(cx, |_, cx| cx.emit(Choice::Filter(None)));
                }),
            ));
            return Some(blank);
        }
        if self.failed {
            let mut blank = Blank::new(
                "The library could not be read.",
                format!(
                    "The server is there, but it did not answer with the {}.",
                    self.kind.name()
                ),
            );
            blank.failed = true;
            let wall = cx.entity().downgrade();
            blank.button = Some((
                "Try again".into(),
                Box::new(move |_, _, cx| {
                    let _ = wall.update(cx, |wall, cx| wall.try_again(cx));
                }),
            ));
            return Some(blank);
        }
        if self.open && self.total == 0 {
            if self.rules.active().next().is_some() {
                return Some(Blank::new(
                    format!("No matching {}", self.kind.name()),
                    "Change or clear your filters.",
                ));
            }
            let (title, then) = empty_words(self.kind, self.totals.get(&WallKind::Songs).copied());
            let mut blank = Blank::new(
                title,
                format!(
                    "Connected to {}, which holds your library. {then}",
                    net.name
                ),
            );
            blank.bold = Some(net.name.clone().into());
            return Some(blank);
        }
        None
    }
}

impl Wall {
    fn header_items(&self, menu: HeaderMenu) -> (Vec<crate::platform::MenuItem>, Vec<Choice>) {
        use crate::platform::MenuItem;
        let mut items = Vec::new();
        let mut choices = Vec::new();
        let mut add = |title: String, checked: bool, choice: Choice| {
            items.push(MenuItem::Action {
                title,
                enabled: true,
                checked,
            });
            choices.push(choice);
        };
        if menu == HeaderMenu::Collection {
            for kind in WallKind::ALL {
                let label = self.totals.get(&kind).map_or_else(
                    || kind.title().to_owned(),
                    |n| format!("{} ({})", kind.title(), words::thousands(*n)),
                );
                add(label, self.kind == kind, Choice::Collection(kind));
            }
        } else {
            for order in self.orders() {
                add(
                    order.label.to_owned(),
                    *order == self.order,
                    Choice::Order(order.clone()),
                );
            }
            for &style in self.kind.styles() {
                add(
                    style.label().into(),
                    self.style == style,
                    Choice::Display(style),
                );
            }
            items.insert(self.orders().len(), MenuItem::Separator);
        }
        (items, choices)
    }

    pub(crate) fn strip(&self) -> f32 {
        STRIP + self.panel_height()
    }

    fn count(&self) -> String {
        if self.rules.active().next().is_some() {
            let Some(&total) = self.totals.get(&self.kind) else {
                return format!("{} matching", words::thousands(self.total as u64));
            };
            return format!(
                "{} of {}",
                words::thousands(self.total as u64),
                self.kind.count(total as usize)
            );
        }
        self.kind.count(self.total)
    }

    fn count_collections(&self, cx: &mut Context<Self>) {
        let Some(net) = &self.net else { return };
        for kind in WallKind::ALL {
            if self.totals.contains_key(&kind) {
                continue;
            }
            let sent_on = net.client.clone();
            let client = sent_on.clone();
            let read = net.rt().spawn(async move {
                Rules::default()
                    .query(kind, kind.default_order().key)
                    .list(&client, 0, 0, false)
                    .await
            });
            cx.spawn(async move |wall, cx| {
                let result = read.await;
                let _ = wall.update(cx, |wall, cx| {
                    let same_net = wall
                        .net
                        .as_ref()
                        .is_some_and(|net| Arc::ptr_eq(&net.client, &sent_on));
                    if !same_net {
                        return;
                    }
                    if let Ok(Ok(page)) = result
                        && wall.revision == page.catalog_revision
                    {
                        wall.totals.insert(kind, page.total);
                    }
                    if kind == WallKind::Songs {
                        wall.songs_checked = true;
                        if wall.open && !wall.failed {
                            wall.ever_listed = true;
                            cx.emit(WallReady);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn header(&self, width: f32, rail: f32, top: f32, cx: &Context<Self>) -> AnyElement {
        let active = self.rules.active().count();
        let enabled = (self.open || self.panel.pending.is_some()) && !self.failed;
        let populated = enabled && (self.total > 0 || active > 0 || self.filters_open);
        Header {
            title: self.kind.title(),
            enabled,
            count: populated.then(|| {
                if self.panel.pending.is_some() {
                    self.counts
                        .values
                        .get(&self.rules)
                        .map_or_else(|| "Updating…".into(), |n| self.kind.count(*n as usize))
                } else {
                    self.count()
                }
            }),
            facts: None,
            order: populated.then_some(self.order.label),
            filter: (self.available()
                && (self.kind != WallKind::Artists || self.listening_supported())
                && (populated || active > 0 || self.filters_open))
                .then_some((active, self.filters_open)),
            panel: self.controls(width, cx),
            gutter: gutter(width),
            scroll_start: self.scroll_start(),
        }
        .render(rail, top, |menu, label| {
            let bounds = Rc::new(Cell::new(None));
            let captured = Rc::clone(&bounds);
            menu.button(
                label,
                if menu == HeaderMenu::Filters {
                    self.filters_open.then_some(menu)
                } else {
                    self.header_menu
                },
            )
            .relative()
            .when(menu != HeaderMenu::Filters, |button| {
                button.child(ritornel_ui::capture_bounds(captured))
            })
            .on_click(cx.listener(
                move |wall, event: &gpui::ClickEvent, window, cx| {
                    if wall.is_stale() {
                        return;
                    }
                    if menu == HeaderMenu::Filters {
                        return wall.toggle_filters(cx);
                    }
                    ritornel_ui::OverlayHost::dismiss(window, cx);
                    let (items, choices) = wall.header_items(menu);
                    let checked = crate::menu::checked_action(&items);
                    let rect = bounds.get().unwrap_or_else(|| {
                        Bounds::new(event.position(), gpui::size(px(0.), px(0.)))
                    });
                    let at = ritornel_ui::controls::menu_anchor(
                        rect,
                        window.viewport_size(),
                        checked.is_some(),
                    );
                    let min_width = f32::from(rect.size.width);
                    wall.header_menu = Some(menu);
                    cx.notify();
                    let serial = wall.visit_serial;
                    let handle = window.window_handle();
                    cx.spawn(async move |wall, cx| {
                        let index =
                            crate::platform::pop_up_menu(handle, items, checked, at, min_width, cx)
                                .await;
                        let _ = wall.update(cx, |wall, cx| {
                            if serial != wall.visit_serial {
                                return;
                            }
                            wall.header_menu = None;
                            cx.notify();
                            if let Some(choice) = index.and_then(|i| choices.into_iter().nth(i)) {
                                cx.emit(choice);
                            }
                        });
                    })
                    .detach();
                },
            ))
        })
    }
}

/// A tile whose row has not been read: the same size, quiet bars for its words.
fn placeholder(index: usize, side: f32) -> impl IntoElement {
    let first = 52. + ((index * 37) % 34) as f32;
    let second = 34. + ((index * 53) % 28) as f32;
    div()
        .flex()
        .flex_col()
        .child(div().size(px(side)).rounded(px(6.)).bg(theme::fill()))
        .child(
            div().mt(px(9.)).h(px(20.)).flex().items_center().child(
                div()
                    .w(px(side * first / 100.))
                    .h(px(10.))
                    .rounded(px(5.))
                    .bg(theme::fill()),
            ),
        )
        .child(
            div().h(px(18.)).flex().items_center().child(
                div()
                    .w(px(side * second / 100.))
                    .h(px(9.))
                    .rounded(px(5.))
                    .bg(theme::fill()),
            ),
        )
}

/// Only the menu or keyboard target gets the full ring. Going up to an
/// artist marks a location briefly without moving keyboard focus there.
fn ring_opacity(
    tile: Subject,
    menu: Option<Subject>,
    selected: Option<Subject>,
    here: Option<(Id, f32)>,
) -> f32 {
    if menu.or(selected) == Some(tile) {
        return 1.;
    }
    here.filter(|(id, _)| menu.is_none() && tile == Subject::Artist(*id))
        .map_or(0., |(_, opacity)| opacity * 0.5)
}

/// Whether an album title can break across two lines: titles with spaces, or
/// scripts without spaces that GPUI's line breaker can split (CJK and Tibetan).
fn wraps_title(title: &str) -> bool {
    title.chars().any(|c| {
        c == ' '
            || matches!(
                c,
                '\u{0F00}'..='\u{0FFF}'
                    | '\u{2E80}'..='\u{9FFF}'
                    | '\u{F900}'..='\u{FAFF}'
                    | '\u{FF65}'..='\u{FF9F}'
                    | '\u{20000}'..='\u{3FFFF}'
            )
    })
}

#[allow(clippy::too_many_arguments)]
fn tile(
    layout: &Layout,
    index: usize,
    row: &Arc<TileRow>,
    ground: (Hsla, Hsla),
    cover: Option<(Arc<gpui::RenderImage>, f32)>,
    selected: bool,
    ring: f32,
    grow: f32,
    away: bool,
    window: &Window,
    cx: &mut Context<Wall>,
) -> impl IntoElement {
    let style = layout.style;
    let plays = row.plays.filter(|_| layout.plays);
    let play_color = if theme::dark() {
        crate::library_header::tinted_text()
    } else {
        theme::dim()
    };
    // Settling, the art is drawn larger about its centre, its place the same.
    let side = layout.side * grow;
    let spill = (side - layout.side) / 2.;
    let radius = if row.round { side / 2. } else { 6. };
    let group: SharedString = format!("tile-{index}").into();
    let mut art = div()
        .id("art")
        .relative()
        .size(px(side))
        .m(px(-spill))
        .rounded(px(radius))
        // Under the pointer the art rises, and pressed it settles.
        .group_hover(group.clone(), theme::lifted)
        .group_active(group.clone(), theme::settled);
    if !away {
        art = art
            .bg(linear_gradient(
                180.,
                linear_color_stop(ground.0, 0.),
                linear_color_stop(ground.1, 1.),
            ))
            .children(crate::frost::piece(crate::frost::ground(ground), 1.));
    }
    let cover = cover.or_else(|| {
        row.no_cover
            .as_ref()
            .map(|name| (theme::soft_cached(name), 1.))
    });
    if let Some((image, opacity)) = cover.filter(|_| !away) {
        art = art.children(crate::frost::piece(
            crate::frost::Fill::Picture(Arc::clone(&image)),
            opacity,
        ));
        art = art.child(theme::art_image(image, side, radius, opacity));
    }
    // An artist with no picture: the first letter of their name, large and
    // white over their soft colour.
    if row.round && row.art.is_none() && !away {
        art = art.child(
            div()
                .absolute()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(side * 0.44))
                .line_height(px(side * 0.44))
                .font_weight(FontWeight::BOLD)
                .text_color(theme::on_media::white())
                .child(row.initial.clone()),
        );
    }
    // A hairline inside the edge, so a dark cover meets a dark page cleanly.
    art = art.when(!away, |art| {
        art.child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size(px(side))
                .rounded(px(radius))
                .border_1()
                .border_color(theme::on_media::art_edge()),
        )
    });
    if ring > 0. && !away {
        art = art.child(crate::marks::artwork_ring(radius, ring));
    }
    // Keep a single unbroken word from breaking mid-word. Scripts without
    // spaces that GPUI's line breaker can split still wrap across two lines.
    let wrap = !style.list() && !row.round && wraps_title(&row.title);
    let title = if wrap {
        crate::record::balanced(
            &row.title,
            layout.side,
            NAME_SIZE,
            FontWeight::MEDIUM.0,
            DISPLAY_FONT,
            window,
        )
    } else {
        None
    }
    .unwrap_or_else(|| row.title.clone());
    let open_row = Arc::clone(row);
    let menu_row = Arc::clone(row);
    div()
        .id(("tile", index))
        .group(group)
        .flex()
        .when(!style.list(), |tile| tile.flex_col())
        .when(style.list(), |tile| {
            tile.items_center()
                .h(px(style.row_height()))
                .gap(px(LIST_GAP))
                .rounded(px(7.))
                .hover(theme::hovered)
        })
        .when(row.round && !style.list(), |tile| {
            tile.items_center().text_center()
        })
        .cursor_pointer()
        .child(art.flex_shrink_0())
        .child(
            div()
                .when(style.list(), |d| d.flex_1().min_w_0())
                .when(!style.list(), |d| d.w_full().mt(px(9.)))
                .child(
                    div()
                        .font_family(DISPLAY_FONT)
                        .text_size(px(NAME_SIZE))
                        .line_height(px(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink())
                        .when(!wrap, |name| name.truncate())
                        .when(wrap, |name| name.w_full().text_ellipsis().line_clamp(2))
                        .child(title),
                )
                .when(!(style.list() && row.round), |d| {
                    d.child(
                        div()
                            .mt(px(2.))
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .text_color(theme::dim())
                            .truncate()
                            .child(row.artist.clone()),
                    )
                })
                .when_some(plays.filter(|_| !style.list()), |d, n| {
                    d.child(
                        div()
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .text_color(play_color)
                            .font_features(crate::bar::tabular())
                            .child(words::plural(n, "play")),
                    )
                }),
        )
        .when(style.list(), |tile| {
            let detail: SharedString = if row.round {
                row.artist.clone()
            } else {
                row.year
                    .map(|y| y.to_string())
                    .unwrap_or_else(|| "—".into())
                    .into()
            };
            tile.when_some(plays, |d, n| {
                d.child(
                    div()
                        .w(px(96.))
                        .text_right()
                        .font_features(crate::bar::tabular())
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .text_color(play_color)
                        .child(words::thousands(n)),
                )
            })
            .child(
                div()
                    .w(px(if row.round { 108. } else { 76. }))
                    .text_right()
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .line_height(px(18.))
                    .font_features(crate::bar::tabular())
                    .pr(px(12.))
                    .child(detail),
            )
        })
        .on_click(
            cx.listener(move |wall, event: &gpui::ClickEvent, _window, cx| {
                if wall.is_stale() {
                    return;
                }
                if event.standard_click() {
                    let art = wall.art_bounds(index);
                    if let Some(art) = art {
                        cx.emit(OpenAlbum {
                            row: Arc::clone(&open_row),
                            art,
                        });
                    }
                }
            }),
        )
        .when(selected, |tile| {
            tile.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        })
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |wall, event: &gpui::MouseDownEvent, window, cx| {
                if wall.is_stale() {
                    return;
                }
                crate::menu::record_menu(wall, Arc::clone(&menu_row), event.position, window, cx);
            }),
        )
}

impl Wall {
    /// Whether the wall is currently preserved read-only across a brief
    /// reconnect, gating mutating and navigational actions.
    pub(crate) fn is_stale(&self) -> bool {
        self.kept.is_some()
    }

    /// The live session the wall is currently reading through, if any.
    pub(crate) fn session_net(&self) -> Option<Arc<Net>> {
        self.net.clone()
    }

    /// Server/hub display name while the wall is preserved read-only across a
    /// brief reconnect; `None` once the link stops, prepares, or reconnects.
    pub(crate) fn reconnecting_name(&self, link: &Link) -> Option<&str> {
        if Self::brief_reconnect(link) {
            self.kept.as_ref().map(|k| k.identity.name.as_str())
        } else {
            None
        }
    }

    /// Whether this session has received its first list response without
    /// failing. Stays true across filter, sort, and collection changes.
    pub(crate) fn listed(&self) -> bool {
        self.ever_listed
    }

    /// Whether the library is confirmed empty (no items, no active filters,
    /// and Songs explicitly counted as zero).
    pub(crate) fn confirmed_empty(&self) -> bool {
        self.open
            && !self.failed
            && self.total == 0
            && self.rules.active().next().is_none()
            && (self.kind == WallKind::Songs || self.totals.get(&WallKind::Songs) == Some(&0))
    }

    /// Whether the wall itself should render a non-hub error or filter-empty
    /// screen rather than the launch waiting overlay.
    pub(crate) fn handles_blank(&self) -> bool {
        (self.failed && !self.failed_for_hub)
            || (self.open
                && self.total == 0
                && !self.confirmed_empty()
                && (self.rules.active().next().is_some()
                    || self.songs_checked
                    || self.totals.contains_key(&WallKind::Songs)))
    }

    pub(crate) fn order_label(&self) -> &'static str {
        self.order.label
    }

    pub(crate) fn filter_count(&self) -> usize {
        self.rules.active().count()
    }

    #[cfg(test)]
    pub(crate) fn selected_id(&self) -> Option<Id> {
        self.selected.as_ref().map(|s| s.id)
    }

    /// A returning cover needs the restored layout before it can take aim.
    pub(crate) fn ready(&self) -> bool {
        self.layout.is_some() || self.failed || (self.open && self.total == 0)
    }

    /// Where row `index`'s art is in the window now.
    pub(crate) fn art_bounds(&self, index: usize) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let (x, y) = layout.origin_of(index)?;
        Some(Bounds::new(
            point(
                px(self.gutter + x),
                px(self.origin_y
                    + self.panel_height()
                    + HEADER
                    + y
                    + if self.style.list() { 6. } else { 0. }
                    - self.top
                    - self.elastic.shown()),
            ),
            size(px(layout.side), px(layout.side)),
        ))
    }
}

/// A collection can be empty while Songs still has loose tracks, or while the
/// Songs total could not be read. Only an explicit zero Song count claims the
/// whole library is empty.
fn empty_words(kind: WallKind, songs: Option<u64>) -> (&'static str, &'static str) {
    match (kind, songs) {
        (_, Some(0)) => (
            "Your library is empty.",
            "There is no music in it yet: when a folder of music has been scanned, your artists and albums will be here.",
        ),
        (WallKind::Artists, _) => (
            "No artists yet.",
            "Browse Songs to find tracks without an artist.",
        ),
        (WallKind::Albums, _) => (
            "No albums yet.",
            "Browse Songs to find tracks without an album.",
        ),
        (WallKind::Songs, _) => (
            "No songs yet.",
            "When a folder of music has been scanned, your songs will be here.",
        ),
    }
}

#[cfg(test)]
impl Wall {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn row_total(&self) -> usize {
        self.total
    }

    pub(crate) fn loaded_rows(&self) -> usize {
        self.pages
            .values()
            .map(|page| match page {
                Page::Ready { rows, .. } => rows.iter().filter(|row| row.is_some()).count(),
                Page::Loading | Page::Failed => 0,
            })
            .sum()
    }
}

#[cfg(test)]
#[allow(
    clippy::result_large_err,
    reason = "a fake server answers with a whole `RpcError`, as the wire carries it"
)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    #[test]
    fn menu_temporarily_owns_the_focus_ring() {
        let id = Id::from_bytes([1; 16]);
        let marked = Subject::Artist(id);
        let focus = Subject::Artist(Id::from_bytes([2; 16]));
        let here = Some((id, 1.));
        assert_eq!(ring_opacity(marked, None, None, here), 0.5);
        assert_eq!(ring_opacity(focus, None, Some(focus), here), 1.);
        assert_eq!(ring_opacity(marked, Some(marked), Some(focus), here), 1.);
        assert_eq!(ring_opacity(focus, Some(marked), Some(focus), here), 0.);
        assert_eq!(ring_opacity(marked, Some(focus), None, here), 0.);
    }

    #[test]
    fn a_wall_says_the_library_is_empty_only_when_it_has_no_songs() {
        assert_eq!(
            empty_words(WallKind::Albums, Some(0)).0,
            "Your library is empty."
        );
        assert_eq!(
            empty_words(WallKind::Artists, Some(0)).0,
            "Your library is empty."
        );
        assert_eq!(empty_words(WallKind::Albums, None).0, "No albums yet.");
        assert_eq!(empty_words(WallKind::Artists, None).0, "No artists yet.");
        assert_eq!(empty_words(WallKind::Albums, Some(12)).0, "No albums yet.");
    }

    impl Wall {
        pub(crate) fn seed_for_overlay_test(&mut self, cx: &mut Context<Self>) -> Arc<Net> {
            let (send, _calls) = mpsc::channel::<String>(1);
            let (_answers, receive) = mpsc::channel(1);
            let _rt = crate::net::rt().enter();
            let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
            let net = Arc::new(Net::satellite(client, true));
            self.net = Some(Arc::clone(&net));
            self.open = true;
            self.ever_listed = true;
            self.total = 1;
            // Asked for already, so drawing the wall reads nothing: the answer
            // would come from a network thread, which GPUI fails the test for.
            self.pages.insert(0, Page::Loading);
            self.sections = vec![("A".into(), 0)];
            cx.notify();
            net
        }

        pub(crate) fn compose_filter_search_for_test(
            &mut self,
            preedit: &str,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            use gpui::EntityInputHandler as _;
            self.open_filter_search_for_test(window, cx);
            let (field, _) = self
                .filter_search
                .as_ref()
                .unwrap_or_else(|| unreachable!("filter search field open"));
            field.update(cx, |f, cx| {
                f.replace_and_mark_text_in_range(None, preedit, None, window, cx);
            });
        }
    }

    type LocateGate = Arc<Mutex<Option<(String, tokio::sync::oneshot::Receiver<()>)>>>;

    /// An answer on its way: the request's parameters, and the frame.
    type Held = (Value, mpsc::Sender<String>, String);

    /// A server in memory with a list of `ROWS` artists or albums for the
    /// wall. It counts initial reads (`offset == 0`) and tail page reads
    /// (`offset > 0`), and while `failing` is set it answers tail pages
    /// with an error, as a satellite does whose hub has gone.
    #[derive(Clone, Default)]
    struct Fake {
        /// While set, pages of rows are answered here and sent when let go.
        held: Arc<Mutex<Option<Vec<Held>>>>,
        /// Albums are titled `<index> of <library revision>`, and songs were played as
        /// often as that revision says.
        stamped: Arc<std::sync::atomic::AtomicBool>,
        images: Vec<Id>,
        opens: Arc<Mutex<HashMap<String, usize>>>,
        pages: Arc<Mutex<HashMap<String, usize>>>,
        /// Calls received and not yet answered.
        unanswered: Arc<std::sync::atomic::AtomicUsize>,
        failing: Arc<std::sync::atomic::AtomicBool>,
        catalog_revision: Arc<std::sync::atomic::AtomicU64>,
        library_revision: Arc<std::sync::atomic::AtomicU64>,
        locate_index: Arc<Mutex<Option<u64>>>,
        locate_for: Arc<Mutex<HashMap<String, Option<u64>>>>,
        hold_locate: LocateGate,
        drift_locate: Arc<std::sync::atomic::AtomicBool>,
        drift_second_page: Arc<std::sync::atomic::AtomicBool>,
        fail_locate: Arc<std::sync::atomic::AtomicBool>,
        album_year: Arc<std::sync::atomic::AtomicI64>,
        queries: Arc<Mutex<Vec<(String, Value)>>>,
        rotate_albums: Arc<std::sync::atomic::AtomicBool>,
        artist_shift: Arc<std::sync::atomic::AtomicU64>,
    }

    const ROWS: u64 = 1_000;
    const PAGES: usize = ROWS as usize / PAGE;

    fn artists(offset: u64, limit: u64, images: &[Id], shift: u64) -> Vec<ArtistRow> {
        (offset..(offset + limit).min(ROWS))
            .map(|position| {
                let index = (position + ROWS - shift) % ROWS;
                let mut id = [0; 16];
                id[..8].copy_from_slice(&index.to_be_bytes());
                ArtistRow {
                    play_count: None,
                    artist_id: Id::from_bytes(id).into(),
                    name: Some(format!("Invented Artist {index:04}")),
                    sort_name: None,
                    album_count: 1,
                    track_count: 1,
                    image_id: images.get(index as usize).copied().map(Into::into),
                    portrait: false,
                }
            })
            .collect()
    }

    fn albums(offset: u64, limit: u64) -> Vec<ritornel_contract::AlbumTile> {
        (offset..(offset + limit).min(ROWS))
            .map(|index| {
                let mut id = [0; 16];
                id[..8].copy_from_slice(&index.to_be_bytes());
                let mut release = [9; 16];
                release[..8].copy_from_slice(&index.to_be_bytes());
                ritornel_contract::AlbumTile {
                    play_count: None,
                    album: AlbumRef::ReleaseGroup {
                        id: Id::from_bytes(id).into(),
                    },
                    shown_release_id: Some(Id::from_bytes(release).into()),
                    title: Some(format!("Invented Album {index:04}")),
                    artist_credit: None,
                    year: None,
                    track_count: 1,
                    duration_ms: 0,
                    version_count: 2,
                    image_id: None,
                    quality: None,
                }
            })
            .collect()
    }

    impl Fake {
        /// A client of it, on the app's network runtime.
        fn client(&self) -> Arc<ritornel_client::Client> {
            let (send, mut calls) = mpsc::channel::<String>(64);
            let (answers, receive) = mpsc::channel(64);
            let _runtime = crate::net::rt().enter();
            let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
            let fake = self.clone();
            crate::net::rt().spawn(async move {
                while let Some(text) = calls.recv().await {
                    fake.unanswered.fetch_add(1, Ordering::SeqCst);
                    let Ok(ritornel_contract::Frame::Request(request)) =
                        ritornel_contract::Frame::decode(&text)
                    else {
                        continue;
                    };
                    let outcome = fake.answer(&request);
                    let gate = (request.method == "artists.locate")
                        .then(|| {
                            let needle = serde_json::to_string(&request.params).unwrap_or_default();
                            let mut slot = fake
                                .hold_locate
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            match slot.take() {
                                Some((key, rx)) if needle.contains(&key) => Some(rx),
                                other => {
                                    *slot = other;
                                    None
                                }
                            }
                        })
                        .flatten();
                    let frame = ritornel_contract::Frame::Response(ritornel_contract::Response {
                        id: Some(request.id),
                        outcome,
                    });
                    let params = request.params.unwrap_or_default();
                    if request.method.ends_with(".list")
                        && params.get("limit") == Some(&json!(PAGE))
                        && let Some(held) = &mut *lock(&fake.held)
                    {
                        held.push((params, answers.clone(), frame.encode()));
                        continue;
                    }
                    if let Some(rx) = gate {
                        let answers = answers.clone();
                        let fake = fake.clone();
                        crate::net::rt().spawn(async move {
                            let _ = rx.await;
                            let _ = answers.send(frame.encode()).await;
                            fake.unanswered.fetch_sub(1, Ordering::SeqCst);
                        });
                        continue;
                    }
                    if answers.send(frame.encode()).await.is_err() {
                        return;
                    }
                    fake.unanswered.fetch_sub(1, Ordering::SeqCst);
                }
            });
            client
        }

        fn answer(
            &self,
            request: &ritornel_contract::Request,
        ) -> Result<Value, ritornel_contract::RpcError> {
            let number = |name: &str| {
                request
                    .params
                    .as_ref()
                    .and_then(|params| params.pointer(name))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            };
            let flag = |name: &str| {
                request
                    .params
                    .as_ref()
                    .and_then(|params| params.pointer(name))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            };
            let method = request.method.as_str();
            let params = request.params.clone().unwrap_or_default();
            if (method == "artists.list" && number("/limit") == 9)
                || method.starts_with("albums.")
                || (method.starts_with("tracks.") && number("/limit") > 0)
            {
                self.queries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((method.to_owned(), params.clone()));
            }
            let offset = number("/offset");
            let limit = number("/limit");
            let answer = match method {
                "tracks.list" => {
                    let rev = self.catalog_revision.load(Ordering::SeqCst).max(1);
                    let library = self.library_revision.load(Ordering::SeqCst).max(rev);
                    let stamped = self.stamped.load(Ordering::SeqCst);
                    let items = (offset..(offset + limit).min(ROWS))
                        .map(|n| {
                            let id = Id::from_bytes(u128::from(n + 1).to_be_bytes());
                            TrackRow {
                                track_id: id.into(),
                                recording_id: id.into(),
                                release_id: Some(id.into()),
                                title: Some(format!("Tune {n:04}")),
                                artist_credit: None,
                                album_title: Some("A Record".into()),
                                disc: None,
                                track: None,
                                year: None,
                                duration_ms: Some(124000),
                                play_count: if stamped { library } else { n },
                                last_played_at_ms: None,
                                added_at_ms: None,
                                copies: vec![],
                                rating: None,
                                loved: false,
                            }
                        })
                        .collect();
                    serde_json::to_value(ritornel_contract::Page {
                        items,
                        total: ROWS,
                        offset,
                        catalog_revision: rev,
                        library_revision: library,
                        sections: None,
                    })
                }
                "artists.list" | "albums.list" => {
                    if offset == 0 && flag("/includeSections") {
                        *self
                            .opens
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .entry(method.to_owned())
                            .or_default() += 1;
                    } else if limit > 0 {
                        *self
                            .pages
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .entry(method.to_owned())
                            .or_default() += 1;
                    }
                    if offset > 0 && self.failing.load(Ordering::SeqCst) {
                        return Err(ritornel_contract::RpcError::new(
                            ritornel_contract::ErrorCode::Unavailable,
                            "Studio Mac does not answer",
                        )
                        .with_reason(ErrorReason::HubUnreachable));
                    }
                    let sections = flag("/includeSections").then(Vec::new);
                    let rev = self.catalog_revision.load(Ordering::SeqCst).max(1);
                    if method == "artists.list" {
                        let drift =
                            offset == PAGE as u64 && self.drift_second_page.load(Ordering::SeqCst);
                        let rev = rev + u64::from(drift);
                        serde_json::to_value(ritornel_contract::Page {
                            items: artists(
                                offset,
                                limit,
                                &self.images,
                                self.artist_shift.load(Ordering::SeqCst),
                            ),
                            total: ROWS,
                            offset,
                            catalog_revision: rev,
                            library_revision: self.library_revision.load(Ordering::SeqCst).max(rev),
                            sections,
                        })
                    } else {
                        // Read once: the rows and what they say they are of
                        // must agree while a test moves the library.
                        let library = self.library_revision.load(Ordering::SeqCst);
                        let total =
                            match params.pointer("/filter/where/kind").and_then(Value::as_str) {
                                Some("ep") => 600,
                                Some("other") => 0,
                                _ => ROWS,
                            };
                        let total = match params
                            .pointer("/filter/where/state")
                            .and_then(Value::as_str)
                        {
                            Some("review") => 7,
                            Some("unmatched") => 10 + library,
                            _ => total,
                        };
                        let mut items = albums(offset, limit.min(total.saturating_sub(offset)));
                        if self.rotate_albums.load(Ordering::SeqCst) {
                            for (i, item) in items.iter_mut().enumerate() {
                                let original = (offset + i as u64 + ROWS - 300) % ROWS;
                                *item = albums(original, 1).remove(0);
                            }
                        }
                        if self.stamped.load(Ordering::SeqCst) {
                            let library = library.max(rev);
                            for (index, item) in (offset..).zip(&mut items) {
                                item.title = Some(format!("{index} of {library}"));
                            }
                        }
                        let year = self.album_year.load(Ordering::SeqCst);
                        if year != 0 {
                            for item in &mut items {
                                item.year = Some(year);
                            }
                        }
                        serde_json::to_value(ritornel_contract::Page {
                            items,
                            total,
                            offset,
                            catalog_revision: rev,
                            library_revision: library.max(rev),
                            sections,
                        })
                    }
                }
                "tracks.locate" | "artists.locate" | "albums.locate" => {
                    if self.fail_locate.load(Ordering::SeqCst) {
                        return Err(ritornel_contract::RpcError::new(
                            ritornel_contract::ErrorCode::Unavailable,
                            "locate failed",
                        ));
                    }
                    let rev = self.catalog_revision.load(Ordering::SeqCst).max(1);
                    let rev = if self.drift_locate.load(Ordering::SeqCst) {
                        rev + 1
                    } else {
                        rev
                    };
                    let body = serde_json::to_string(&request.params).unwrap_or_default();
                    let specific = self
                        .locate_for
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .iter()
                        .find_map(|(key, value)| body.contains(key).then_some(*value));
                    let index = specific.unwrap_or_else(|| {
                        *self
                            .locate_index
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    });
                    Ok(json!({
                        "index": index,
                        "total": ROWS,
                        "catalogRevision": rev,
                        "libraryRevision": self.library_revision.load(Ordering::SeqCst).max(rev),
                    }))
                }
                _ => {
                    return Err(ritornel_contract::RpcError::new(
                        ritornel_contract::ErrorCode::Unsupported,
                        "not in this test",
                    ));
                }
            };
            answer.map_err(|error| {
                ritornel_contract::RpcError::new(
                    ritornel_contract::ErrorCode::Internal,
                    error.to_string(),
                )
            })
        }

        /// The offsets of the pages held, as they came: two asked for at once
        /// may come either way round.
        fn held(&self) -> Vec<u64> {
            let held = lock(&self.held);
            let offset = |(params, ..): &Held| params.pointer("/offset").and_then(Value::as_u64);
            held.iter().flatten().filter_map(offset).collect()
        }

        /// Sends the `at`th answer held, however long ago it was made.
        fn let_go(&self, at: usize) {
            let (_, answers, frame) = lock(&self.held)
                .as_mut()
                .map(|held| held.remove(at))
                .unwrap_or_else(|| unreachable!("nothing is held"));
            let _ = answers.blocking_send(frame);
            self.unanswered.fetch_sub(1, Ordering::SeqCst);
        }

        fn asked_opens(&self, method: &str) -> usize {
            self.opens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(method)
                .copied()
                .unwrap_or(0)
        }

        fn asked_pages(&self, method: &str) -> usize {
            self.pages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(method)
                .copied()
                .unwrap_or(0)
        }
    }

    use gpui::{AppContext as _, VisualContext as _};
    use std::sync::atomic::Ordering;

    fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        value
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A wall in a window, reading through `net`, alongside its `Link` entity.
    fn wall_with_link(
        net: Net,
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::Entity<Wall>,
        gpui::Entity<Link>,
        &mut gpui::VisualTestContext,
    ) {
        // The answers come on the app's own network runtime, as they do
        // when it runs: from another thread. The clock stays the test's.
        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        let for_wall = link.clone();
        let (wall, cx) = cx.add_window_view(|_, cx| {
            let player = cx.new(|cx| crate::player::Player::unheard(&for_wall, cx));
            Wall::new(for_wall, player, cx)
        });
        wall.update(cx, |wall, cx| wall.start(Arc::new(net), cx));
        (wall, link, cx)
    }

    /// A wall in a window, reading through `net`.
    fn wall(
        net: Net,
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<Wall>, &mut gpui::VisualTestContext) {
        let (wall, _, cx) = wall_with_link(net, cx);
        (wall, cx)
    }

    /// The most pages a test lets the wall ask for: a wall that asks
    /// again and again is caught at this, not waited on for ever.
    const RUNAWAY: usize = 60;

    /// Runs the window until `done` holds of the wall and every call the
    /// server has had is answered and taken in.
    fn until(
        wall: &gpui::Entity<Wall>,
        fake: &Fake,
        cx: &mut gpui::VisualTestContext,
        done: impl Fn(&Wall) -> bool,
    ) {
        // A wall that stops asking for good is caught too.
        let began = Instant::now();
        loop {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the wall never settled"
            );
            cx.run_until_parked();
            let (settled, held) = wall.read_with(cx, |wall, _| (done(wall), wall.pages_in_flight));
            let quiet = held == 0 && fake.unanswered.load(Ordering::SeqCst) == 0;
            assert!(
                fake.asked_pages("artists.list") + fake.asked_pages("albums.list") <= RUNAWAY,
                "the wall keeps asking"
            );
            if settled && quiet {
                return;
            }
            std::thread::yield_now();
        }
    }

    /// Draws `frames` frames, as a window does while anything on it moves,
    /// and takes in whatever the wall asked meanwhile.
    fn draw(
        wall: &gpui::Entity<Wall>,
        fake: &Fake,
        frames: usize,
        cx: &mut gpui::VisualTestContext,
    ) {
        for _ in 0..frames {
            cx.update(|window, _| window.refresh());
            until(wall, fake, cx, |_| true);
        }
    }

    fn read(wall: &Wall) -> usize {
        wall.pages
            .values()
            .filter(|page| matches!(page, Page::Ready { .. }))
            .count()
    }

    /// Runs the window until `done`, with answers still on their way.
    fn wait_for(
        wall: &gpui::Entity<Wall>,
        cx: &mut gpui::VisualTestContext,
        what: &str,
        mut done: impl FnMut(&mut Wall) -> bool,
    ) {
        let began = Instant::now();
        loop {
            cx.run_until_parked();
            if wall.update(cx, |wall, _| done(wall)) {
                return;
            }
            assert!(began.elapsed() < Duration::from_secs(60), "never {what}");
            std::thread::yield_now();
        }
    }

    /// A wall of rated albums, whose order may change with no word from the
    /// catalog, read to the end at library revision 10.
    fn live_wall(
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::Entity<Wall>,
        gpui::Entity<Link>,
        Fake,
        &mut gpui::VisualTestContext,
    ) {
        stamped_wall(Rules::default().toggle(Rule::Stars(80), 0), cx)
    }

    /// A wall of albums by title, read to the end at library revision 10. Each title
    /// says at which revision it was read.
    fn stamped_wall(
        rules: Rules,
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::Entity<Wall>,
        gpui::Entity<Link>,
        Fake,
        &mut gpui::VisualTestContext,
    ) {
        let fake = Fake::default();
        fake.stamped.store(true, Ordering::SeqCst);
        fake.library_revision.store(10, Ordering::SeqCst);
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        wall.update(cx, |wall, cx| {
            wall.reset(WallKind::Albums, BY_TITLE, cx);
            wall.rules = rules;
            wall.open(cx);
        });
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        // One read a second at most, on the test's clock and not on real time.
        wall.update(cx, |wall, _| {
            wall.last_replace = Some(Instant::now() + Duration::from_secs(3600));
        });
        (wall, link, fake, cx)
    }

    /// The library moves on, and the wall is told if `told`.
    fn library_moves(
        fake: &Fake,
        link: &gpui::Entity<Link>,
        told: bool,
        cx: &mut gpui::VisualTestContext,
    ) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};
        let library_revision = fake.library_revision.fetch_add(1, Ordering::SeqCst) + 1;
        if told {
            link.update(cx, |_, cx| {
                cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                    library_revision,
                    catalog_revision: 1,
                    changed: vec![LibraryChange::Ratings],
                })));
            });
        }
    }

    /// A picture comes, and the wall is told and reads what it must.
    fn pictures_come(fake: &Fake, link: &gpui::Entity<Link>, cx: &mut gpui::VisualTestContext) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};
        let event = LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: fake.library_revision.fetch_add(1, Ordering::SeqCst) + 1,
            catalog_revision: fake.catalog_revision.load(Ordering::SeqCst).max(1),
            changed: vec![LibraryChange::Artwork],
        }));
        link.update(cx, |_, cx| cx.emit(event));
        cx.executor().advance_clock(Duration::from_secs(2));
    }

    fn drop_and_return(
        wall: &gpui::Entity<Wall>,
        link: &gpui::Entity<Link>,
        fake: &Fake,
        cx: &mut gpui::VisualTestContext,
    ) {
        link.update(cx, |link, cx| {
            link.state = State::Away {
                why: Why::Lost,
                message: None,
                data_dir: None,
            };
            cx.emit(LinkEvent::Away);
        });
        assert!(wall.read_with(cx, |wall, _| wall.is_stale()));
        let again = Arc::new(Net::satellite(fake.client(), true));
        link.update(cx, |link, cx| {
            link.state = State::Connected(Arc::clone(&again));
            cx.emit(LinkEvent::Connected(again));
        });
    }

    /// Every row the wall can draw or open is of the list it shows, where it
    /// is in that list.
    fn assert_one_list(wall: &mut Wall) {
        let library = wall.library_revision;
        for index in 0..wall.total {
            if let Some(row) = wall.row(index) {
                assert_eq!(row.title.as_ref(), format!("{index} of {library}"));
            }
        }
        assert!(wall.pages_in_flight <= PAGES_IN_FLIGHT);
    }

    /// Waits for every page to be read at library revision `library`.
    fn all_read_at(
        library: u64,
        wall: &gpui::Entity<Wall>,
        fake: &Fake,
        cx: &mut gpui::VisualTestContext,
    ) {
        cx.executor().advance_clock(Duration::from_secs(2));
        until(wall, fake, cx, |wall| {
            wall.library_revision == library && read(wall) == PAGES
        });
        wall.update(cx, |wall, _| assert_one_list(wall));
    }

    /// Forgets all pages but the one of `index`, there, with every read held.
    fn only_page_of(
        index: usize,
        wall: &gpui::Entity<Wall>,
        fake: &Fake,
        cx: &mut gpui::VisualTestContext,
    ) {
        *lock(&fake.held) = Some(Vec::new());
        wall.update(cx, |wall, cx| {
            wall.pages.retain(|page, _| *page == index / PAGE);
            wall.jump(index);
            cx.notify();
        });
    }

    #[gpui::test]
    fn far_pages_are_read_two_at_a_time_nearest_first(cx: &mut gpui::TestAppContext) {
        let (wall, _link, fake, cx) = live_wall(cx);
        only_page_of(520, &wall, &fake, cx);
        for two in [400, 600, 300, 700, 200, 800, 100, 900, 0].windows(2) {
            wait_for(&wall, cx, "asked for two pages", |_| fake.held().len() > 1);
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            let mut held = fake.held();
            let nearest = held.iter().position(|page| Some(page) == two.first());
            held.sort_by_key(|page| page.abs_diff(500) * 2 + u64::from(*page > 500));
            assert_eq!(held, two);
            fake.let_go(nearest.unwrap_or(0));
        }
    }

    #[gpui::test]
    fn jump_is_read_while_a_far_page_is(cx: &mut gpui::TestAppContext) {
        let (wall, _link, fake, cx) = live_wall(cx);
        only_page_of(520, &wall, &fake, cx);
        wait_for(&wall, cx, "asked for a page", |_| fake.held().len() == 2);
        wall.update(cx, |wall, cx| {
            wall.jump(950);
            cx.notify();
        });
        wait_for(&wall, cx, "asked for the page on screen", |_| {
            fake.held().len() == 3 && fake.held().last() == Some(&900)
        });
    }

    #[gpui::test]
    fn page_read_as_the_library_changes_is_not_shown(cx: &mut gpui::TestAppContext) {
        let (wall, link, fake, cx) = live_wall(cx);
        // The library moves before the wall hears of it, and a page is read.
        library_moves(&fake, &link, false, cx);
        only_page_of(520, &wall, &fake, cx);
        wait_for(&wall, cx, "asked for a page", |_| !fake.held().is_empty());
        let near = fake.held().first().copied().unwrap_or(0) as usize;
        fake.let_go(0);
        wait_for(&wall, cx, "heard of the change", |wall| {
            wall.replacing.is_some()
        });
        wall.update(cx, |wall, _| {
            assert!(wall.row(near).is_none(), "a row of another list");
            assert_one_list(wall);
        });
    }

    #[gpui::test]
    fn late_answers_from_before_a_refresh_are_let_go(cx: &mut gpui::TestAppContext) {
        let (wall, link, fake, cx) = live_wall(cx);
        only_page_of(520, &wall, &fake, cx);
        wait_for(&wall, cx, "asked for two pages", |_| fake.held().len() == 2);
        library_moves(&fake, &link, true, cx);
        cx.executor().advance_clock(Duration::from_secs(2));
        // The refresh is asked for after them, and answered before.
        wait_for(&wall, cx, "asked again", |_| fake.held().len() == 3);
        fake.let_go(2);
        wait_for(&wall, cx, "refreshed", |wall| wall.library_revision == 11);
        wait_for(&wall, cx, "asked for pages of the new list", |_| {
            fake.held().len() == 4
        });
        // The late ones go first. Taken in at any time after, one would leave
        // fewer reads counted than are on their way, for good.
        fake.let_go(0);
        fake.let_go(0);
        for _ in 1..PAGES {
            wait_for(&wall, cx, "counted what is on its way", |wall| {
                wall.pages_in_flight > 0 && fake.held().len() == wall.pages_in_flight
            });
            wall.update(cx, |wall, _| assert_one_list(wall));
            fake.let_go(0);
        }
        wait_for(&wall, cx, "read it all", |wall| read(wall) == PAGES);
    }

    #[gpui::test]
    fn click_during_a_refresh_opens_what_is_drawn(cx: &mut gpui::TestAppContext) {
        let (wall, link, fake, cx) = live_wall(cx);
        let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
        let heard = Rc::clone(&opened);
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&wall, move |_, event: &OpenAlbum, _| {
                heard.borrow_mut().push(event.row.title.to_string());
            })
        });
        // The page on screen is read at 11, in a wall still of 10.
        library_moves(&fake, &link, false, cx);
        only_page_of(520, &wall, &fake, cx);
        wall.update(cx, |wall, cx| {
            wall.pages.clear();
            cx.notify();
        });
        wait_for(&wall, cx, "asked for the page on screen", |_| {
            fake.held().contains(&500)
        });
        let at = fake.held().iter().position(|offset| *offset == 500);
        fake.let_go(at.unwrap_or(0));
        wait_for(&wall, cx, "began to refresh", |wall| {
            wall.replacing.is_some()
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let click = |cx: &mut gpui::VisualTestContext| {
            let art = wall.read_with(cx, |wall, _| wall.art_bounds(520));
            cx.simulate_click(art.unwrap_or_default().center(), gpui::Modifiers::none());
        };
        click(cx);
        assert!(opened.borrow().is_empty(), "{:?}", opened.borrow());

        *lock(&fake.held) = None;
        cx.executor().advance_clock(Duration::from_secs(2));
        wait_for(&wall, cx, "refreshed", |wall| {
            wall.library_revision == 11 && wall.row(520).is_some()
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        click(cx);
        assert_eq!(*opened.borrow(), ["520 of 11"]);
    }

    #[gpui::test]
    fn fling_reads_on_after_the_connection_drops(cx: &mut gpui::TestAppContext) {
        let (wall, link, fake, cx) = live_wall(cx);
        only_page_of(0, &wall, &fake, cx);
        wall.update(cx, |wall, cx| {
            let now = scroll_steady(wall, 0., 20_000., 772.);
            wall.plan(772., 464, 2., now, cx);
        });
        let flung = wall.read_with(cx, |wall, _| wall.pages_in_flight);
        assert!(flung > 1, "{flung}");
        wait_for(&wall, cx, "asked", |_| fake.held().len() == flung);

        library_moves(&fake, &link, false, cx);
        drop_and_return(&wall, &link, &fake, cx);
        cx.executor().advance_clock(Duration::from_secs(2));
        wait_for(&wall, cx, "asked again", |_| fake.held().len() > flung);
        // What the old connection still had to say comes first.
        for _ in 0..flung {
            fake.let_go(0);
        }
        wall.update(cx, |wall, _| assert_one_list(wall));
        while let Some(last) = fake.held().len().checked_sub(1) {
            fake.let_go(last);
        }
        *lock(&fake.held) = None;
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        wall.update(cx, |wall, _| {
            assert_eq!(wall.library_revision, 11);
            assert_one_list(wall);
        });
    }

    /// Scrolls, typed names, library changes, dropped connections and answers
    /// let go in any order: no row is ever of another list than the wall's,
    /// and in the end every page is read.
    #[gpui::test]
    fn rows_stay_of_one_list_whatever_the_order(cx: &mut gpui::TestAppContext) {
        let (wall, link, fake, cx) = live_wall(cx);
        only_page_of(520, &wall, &fake, cx);
        let mut state = 0x9e37_79b9_u64;
        let mut roll = |sides: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % sides
        };
        // Pages let go that were of the wall's list, and of another: enough of
        // each, however the network's thread and this one take turns.
        let (mut same, mut other) = (0, 0);
        let began = Instant::now();
        while same < 10 || other < 10 {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "never saw 10 of each: {same} and {other}"
            );
            let index = roll(ROWS) as usize;
            match roll(100) {
                0..8 => wall.update(cx, |wall, cx| {
                    wall.jump(index);
                    cx.notify();
                }),
                8..12 => wall.update(cx, |wall, cx| {
                    let speed = if index.is_multiple_of(2) {
                        47_000.
                    } else {
                        -4_000.
                    };
                    let now = scroll_steady(wall, wall.top, speed, 772.);
                    wall.plan(772., 464, 2., now, cx);
                }),
                12..14 => {
                    *lock(&fake.locate_index) = Some(index as u64);
                    wall.update_in(cx, |wall, window, cx| {
                        wall.typed = index.to_string();
                        wall.ask(window, cx);
                    });
                }
                14 => library_moves(&fake, &link, roll(2) == 0, cx),
                15 => drop_and_return(&wall, &link, &fake, cx),
                16..30 => cx.executor().advance_clock(Duration::from_secs(1)),
                _ => {
                    let held = fake.held().len() as u64;
                    if held > 0 {
                        let at = roll(held) as usize;
                        let library = wall.read_with(cx, |wall, _| wall.library_revision);
                        let of_wall = format!("of {library}\"");
                        let page = lock(&fake.held)
                            .as_ref()
                            .and_then(|held| held.get(at).cloned());
                        if let Some((params, _, frame)) = page
                            && params.get("includeSections").is_none()
                        {
                            match frame.contains(&of_wall) {
                                true => same += 1,
                                false => other += 1,
                            }
                        }
                        fake.let_go(at);
                    }
                }
            }
            // Time for an answer let go to come over the network's thread.
            for _ in 0..20 {
                cx.run_until_parked();
                std::thread::yield_now();
            }
            wall.update(cx, |wall, _| assert_one_list(wall));
        }
        while !fake.held().is_empty() {
            fake.let_go(0);
        }
        *lock(&fake.held) = None;
        library_moves(&fake, &link, true, cx);
        cx.executor().advance_clock(RETRY_MOST);
        let library = fake.library_revision.load(Ordering::SeqCst);
        wait_for(&wall, cx, "read it all", |wall| {
            read(wall) == PAGES && wall.library_revision == library
        });
        wall.update(cx, |wall, _| assert_one_list(wall));
    }

    #[gpui::test]
    fn a_wall_whose_windows_fail_asks_again_only_after_waits_that_grow(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        fake.failing.store(true, Ordering::SeqCst);
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| wall.failures > 0);
        let first = fake.asked_pages("artists.list");
        assert!((1..=PAGES_IN_FLIGHT).contains(&first), "{first}");
        // Frame after frame, nothing more is asked while the wait lasts.
        draw(&wall, &fake, 60, cx);
        assert_eq!(fake.asked_pages("artists.list"), first);

        // A minute: asked again after 1, 2, 4, 8 and 16 seconds, at most
        // a few pages each time.
        for _ in 0..60 {
            cx.executor().advance_clock(Duration::from_secs(1));
            draw(&wall, &fake, 1, cx);
        }
        let minute = fake.asked_pages("artists.list");
        assert!(minute <= first + 5 * PAGES_IN_FLIGHT, "{minute}");
        assert_eq!(wall.read_with(cx, |wall, _| wall.failures), 6);

        // The server answers again: after the wait, every page is read.
        fake.failing.store(false, Ordering::SeqCst);
        cx.executor().advance_clock(RETRY_MOST);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        assert_eq!(fake.asked_opens("artists.list"), 1);
    }

    #[gpui::test]
    fn while_the_hub_is_away_the_wall_reads_nothing_and_resumes_once_when_it_is_back(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        let client = fake.client();
        let (wall, cx) = wall(Net::satellite(Arc::clone(&client), true), cx);
        // The hub goes as the wall opens.
        wall.update(cx, |wall, cx| {
            wall.restated(Arc::new(Net::satellite(Arc::clone(&client), false)), cx)
        });
        until(&wall, &fake, cx, |wall| wall.open);
        draw(&wall, &fake, 60, cx);
        cx.executor().advance_clock(Duration::from_secs(60));
        draw(&wall, &fake, 1, cx);
        assert_eq!(fake.asked_pages("artists.list"), 0);
        assert_eq!(fake.asked_opens("artists.list"), 1);

        // Back: refreshed once, and the rest of the wall is read.
        let back = || Arc::new(Net::satellite(Arc::clone(&client), true));
        wall.update(cx, |wall, cx| wall.restated(back(), cx));
        cx.executor().advance_clock(Duration::from_secs(1));
        until(&wall, &fake, cx, |wall| {
            read(wall) == PAGES && wall.replacing.is_none()
        });
        assert_eq!(fake.asked_opens("artists.list"), 2);
        assert_eq!(fake.asked_pages("artists.list"), PAGES - 1);

        // Told again that it answers, the wall asks nothing more.
        wall.update(cx, |wall, cx| wall.restated(back(), cx));
        cx.executor().advance_clock(Duration::from_secs(5));
        draw(&wall, &fake, 10, cx);
        assert_eq!(fake.asked_opens("artists.list"), 2);
        assert_eq!(fake.asked_pages("artists.list"), PAGES - 1);
    }

    #[gpui::test]
    fn restored_visit_retries_a_late_hub_failure(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |w| read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        let visit = wall.update(cx, |w, cx| {
            w.jump(500);
            let visit = w.leave(cx);
            w.collection(WallKind::Albums, cx);
            visit
        });
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        let anchor = visit.anchor.unwrap_or_else(|| unreachable!("saved anchor"));
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(anchor.index as u64);
        // The first read at the saved offset reports the hub unreachable,
        // although its status already says it is back.
        fake.failing.store(true, Ordering::SeqCst);
        wall.update(cx, |w, cx| w.restore(&visit, cx));
        until(&wall, &fake, cx, |w| w.failed);
        assert!(wall.read_with(cx, |w, _| w.failed_for_hub));
        fake.failing.store(false, Ordering::SeqCst);
        cx.executor().advance_clock(RETRY_MOST);
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        assert_eq!(wall.read_with(cx, |w, _| w.top), visit.top);
    }

    #[gpui::test]
    fn another_wall_chosen_after_failures_is_read_at_once(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        fake.failing.store(true, Ordering::SeqCst);
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| wall.failures > 0);
        // The server answers again; the wait is the old wall's, not the new one's.
        fake.failing.store(false, Ordering::SeqCst);
        wall.update(cx, |wall, cx| wall.collection(WallKind::Albums, cx));
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        assert_eq!(fake.asked_opens("artists.list"), 1);
        assert_eq!(fake.asked_opens("albums.list"), 1);
    }

    #[gpui::test]
    fn a_wall_opened_while_the_hub_is_away_waits_for_it(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let client = fake.client();
        let (wall, cx) = wall(Net::satellite(Arc::clone(&client), false), cx);
        draw(&wall, &fake, 10, cx);
        let waiting = wall.read_with(cx, |wall, _| wall.failed && wall.failed_for_hub);
        assert!(waiting);
        assert_eq!(fake.asked_opens("artists.list"), 0);

        let back = Arc::new(Net::satellite(Arc::clone(&client), true));
        wall.update(cx, |wall, cx| wall.restated(back, cx));
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        assert_eq!(fake.asked_opens("artists.list"), 1);
    }

    #[gpui::test]
    fn library_event_whose_library_revision_leads_catalog_revision_settles_in_one_refresh(
        cx: &mut gpui::TestAppContext,
    ) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};

        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        assert_eq!(fake.asked_opens("artists.list"), 1);
        assert_eq!(wall.read_with(cx, |wall, _| wall.revision), 1);

        // Catalog advances to 2 while library_revision is already ahead at 4.
        fake.catalog_revision.store(2, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 4,
                catalog_revision: 2,
                changed: vec![LibraryChange::Membership],
            })));
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |wall| {
            wall.revision == 2 && wall.replacing.is_none()
        });
        assert_eq!(fake.asked_opens("artists.list"), 2);

        // Frame after frame, no refresh loop occurs once catalog_revision matches.
        draw(&wall, &fake, 10, cx);
        cx.executor().advance_clock(Duration::from_secs(5));
        draw(&wall, &fake, 5, cx);
        assert_eq!(fake.asked_opens("artists.list"), 2);
    }

    #[gpui::test]
    fn pictures_that_come_leave_far_pages_until_they_are_near(cx: &mut gpui::TestAppContext) {
        let (wall, link, fake, cx) = stamped_wall(Rules::default(), cx);
        let asked = || {
            let pages = fake.asked_pages("albums.list");
            (fake.asked_opens("albums.list"), pages)
        };
        let title = |index, cx: &mut gpui::VisualTestContext| {
            wall.update(cx, |wall, _| wall.row(index).map(|row| row.title.clone()))
        };
        let jump = |index, cx: &mut gpui::VisualTestContext| {
            wall.update(cx, |wall, cx| {
                wall.jump(index);
                cx.notify();
            });
        };
        let (opens, pages) = asked();
        pictures_come(&fake, &link, cx);
        until(&wall, &fake, cx, |wall| wall.library_revision == 11);
        draw(&wall, &fake, 5, cx);
        // The page in sight alone is read, and the others have the rows they had.
        assert_eq!(asked(), (opens + 1, pages));
        assert_eq!(wall.read_with(cx, |wall, _| read(wall)), PAGES);
        assert_eq!(title(0, cx).as_deref(), Some("0 of 11"));
        assert_eq!(title(950, cx).as_deref(), Some("950 of 10"));

        // Near, one is read again, and shows the rows it has until then.
        *lock(&fake.held) = Some(Vec::new());
        jump(550, cx);
        wait_for(&wall, cx, "asked for the page on screen", |_| {
            fake.held().contains(&500)
        });
        assert_eq!(title(550, cx).as_deref(), Some("550 of 10"));
        while !fake.held().is_empty() {
            fake.let_go(0);
        }
        *lock(&fake.held) = None;
        draw(&wall, &fake, 5, cx);
        assert_eq!(title(550, cx).as_deref(), Some("550 of 11"));

        // So it does when the read fails, until it is asked for again.
        fake.failing.store(true, Ordering::SeqCst);
        jump(950, cx);
        until(&wall, &fake, cx, |wall| wall.failures > 0);
        assert_eq!(title(950, cx).as_deref(), Some("950 of 10"));
        fake.failing.store(false, Ordering::SeqCst);
        cx.executor().advance_clock(RETRY_MOST);
        draw(&wall, &fake, 5, cx);
        assert_eq!(title(950, cx).as_deref(), Some("950 of 11"));
    }

    #[gpui::test]
    fn pages_go_where_rows_may_have_moved(cx: &mut gpui::TestAppContext) {
        let (wall, link, fake, cx) = stamped_wall(Rules::default(), cx);
        // The catalog changed.
        fake.catalog_revision.store(2, Ordering::SeqCst);
        pictures_come(&fake, &link, cx);
        all_read_at(11, &wall, &fake, cx);

        // The server went and came back. Its catalog revision is the same, and the
        // library may be one restored from a backup.
        library_moves(&fake, &link, false, cx);
        drop_and_return(&wall, &link, &fake, cx);
        pictures_come(&fake, &link, cx);
        all_read_at(13, &wall, &fake, cx);

        // The hub did.
        let returned = Arc::new(Net::satellite(fake.client(), true));
        wall.update(cx, |wall, cx| {
            let away = Arc::new(Net::satellite(fake.client(), false));
            wall.restated(away, cx);
        });
        library_moves(&fake, &link, false, cx);
        wall.update(cx, |wall, cx| wall.restated(returned, cx));
        all_read_at(14, &wall, &fake, cx);
    }

    /// A list of more pages than are kept, read elsewhere than where it is now. Those
    /// drawn longest ago go.
    #[gpui::test]
    fn a_refresh_keeps_no_more_pages_than_a_read(cx: &mut gpui::TestAppContext) {
        let (wall, link, fake, cx) = stamped_wall(Rules::default(), cx);
        let most = KEEP_PAGES + 2;
        // No other read comes in and puts a page out.
        *lock(&fake.held) = Some(Vec::new());
        wall.update(cx, |wall, _| {
            // The later in the list, the longer ago, and all before the next frame.
            wall.frame += most as u64;
            let far = |number| {
                let rows = Vec::new();
                let (used, old) = ((most - number) as u64, false);
                (number, Page::Ready { rows, used, old })
            };
            wall.pages = (1..=most).map(far).collect();
        });
        pictures_come(&fake, &link, cx);
        let is_refresh = |(params, ..): &Held| params.get("includeSections").is_some();
        let refresh = || lock(&fake.held).iter().flatten().position(is_refresh);
        wait_for(&wall, cx, "refreshed", |_| refresh().is_some());
        fake.let_go(refresh().unwrap_or_default());
        wait_for(&wall, cx, "took the refresh in", |wall| {
            wall.library_revision == 11
        });
        wall.update(cx, |wall, _| {
            let mut kept: Vec<usize> = wall.pages.keys().copied().collect();
            kept.sort_unstable();
            assert!(kept.into_iter().eq(0..KEEP_PAGES));
            assert_eq!(read(wall), KEEP_PAGES);
        });
    }

    #[gpui::test]
    fn pages_go_where_the_list_is_another(cx: &mut gpui::TestAppContext) {
        let (wall, link, fake, cx) = stamped_wall(Rules::default(), cx);
        wall.update(cx, |wall, _| wall.total -= 1);
        pictures_come(&fake, &link, cx);
        all_read_at(11, &wall, &fake, cx);

        // What was added in the last days is told from a moment that moves on.
        wall.update(cx, |wall, _| {
            wall.rules = Rules::default().toggle(Rule::Added(30), 0);
        });
        pictures_come(&fake, &link, cx);
        all_read_at(12, &wall, &fake, cx);
    }

    /// A cover that was downloaded raises no catalog revision. The wall reads its rows
    /// again where it is, once for a burst, and asks again for what was missing.
    #[gpui::test]
    fn artwork_refreshes_the_wall_in_place(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};

        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        let (top, missing_epoch) = wall.update(cx, |wall, _| {
            wall.top = 900.;
            wall.covers.missing.insert((Id::from_bytes([9; 16]), 64));
            (wall.top, wall.covers.missing_epoch)
        });
        draw(&wall, &fake, 1, cx);
        let lists = fake.asked_opens("artists.list");
        let artwork = |library_revision| {
            LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision,
                catalog_revision: 1,
                changed: vec![LibraryChange::Artwork],
            }))
        };
        fake.library_revision.store(4, Ordering::SeqCst);
        link.update(cx, |_, cx| (2..=4).for_each(|at| cx.emit(artwork(at))));
        wall.read_with(cx, |wall, _| {
            assert!(wall.covers.missing.is_empty());
            assert_eq!(wall.covers.missing_epoch, missing_epoch + 3);
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |wall| wall.library_revision == 4);
        // The rest of the burst came while that was scheduled.
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |wall| wall.replacing.is_none());
        let asked = fake.asked_opens("artists.list") - lists;
        assert!((1..=2).contains(&asked), "{asked}");
        draw(&wall, &fake, 5, cx);
        wall.read_with(cx, |wall, _| {
            assert_eq!(wall.revision, 1);
            assert!((wall.top - top).abs() < 1., "{} {top}", wall.top);
        });
        // One that it has read already is no reason to read again.
        let asked = fake.asked_opens("artists.list");
        link.update(cx, |_, cx| cx.emit(artwork(4)));
        cx.executor().advance_clock(Duration::from_secs(3));
        draw(&wall, &fake, 3, cx);
        assert_eq!(fake.asked_opens("artists.list"), asked);
    }

    #[gpui::test]
    fn leaving_with_filters_open_preserves_the_initial_read(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| {
            assert!(!w.open);
            let opening = w.opening;
            w.heard_library_revision = 1;
            w.toggle_filters(cx);
            w.seen(false, cx);
            assert_eq!(w.opening, opening);
        });
        until(&wall, &fake, cx, |w| w.open);
        wall.update(cx, |w, cx| w.seen(true, cx));
        until(&wall, &fake, cx, |w| w.replacing.is_none());
        assert_eq!(fake.asked_opens("artists.list"), 1);
    }

    #[gpui::test]
    fn persistent_page_drift_publishes_only_matching_rows(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        cx.simulate_resize(size(px(1100.), px(900.)));
        until(&wall, &fake, cx, |w| read(w) == PAGES);
        fake.catalog_revision.store(2, Ordering::SeqCst);
        fake.drift_second_page.store(true, Ordering::SeqCst);
        wall.update(cx, |w, cx| {
            w.jump(95);
            w.heard_library(2, cx);
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        while wall.read_with(cx, |w, _| w.replacing.is_some()) {
            assert!(
                Instant::now() < deadline,
                "the wall never published a revision"
            );
            assert!(fake.asked_opens("artists.list") <= 4, "unbounded refreshes");
            cx.executor().advance_clock(Duration::from_secs(2));
            cx.run_until_parked();
            std::thread::yield_now();
        }
        draw(&wall, &fake, 3, cx);
        assert_eq!(fake.asked_opens("artists.list"), 4);
        wall.update(cx, |w, cx| {
            assert_eq!(w.revision, 2);
            assert!(w.row(99).is_some());
            assert!(matches!(w.pages.get(&1), Some(Page::Failed)));
            assert!(w.replacing.is_none());
            fake.drift_second_page.store(false, Ordering::SeqCst);
            fake.catalog_revision.store(3, Ordering::SeqCst);
            w.heard_library(3, cx);
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |w| w.revision == 3 && read(w) == PAGES);
    }

    #[gpui::test]
    fn artwork_swaps_both_visible_pages_together(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};

        let fake = Fake::default();
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        cx.simulate_resize(size(px(1100.), px(900.)));
        until(&wall, &fake, cx, |w| read(w) == PAGES);
        let epoch = wall.update(cx, |w, cx| {
            let layout = w.layout.as_ref().unwrap_or_else(|| unreachable!());
            w.top = HEADER + layout.y_of(95);
            w.seen(false, cx);
            w.epoch
        });
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(95);
        let artwork = |revision| {
            LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: revision,
                catalog_revision: 1,
                changed: vec![LibraryChange::Artwork],
            }))
        };
        link.update(cx, |_, cx| cx.emit(artwork(2)));
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        wall.update(cx, |w, cx| {
            assert!(w.freshness.is_stale() && w.replacing.is_none());
            assert_eq!(w.epoch, epoch);
            assert_eq!(read(w), PAGES);
            w.last_replace = Some(Instant::now());
            w.seen(true, cx);
            assert!(w.replacing.is_some());
            w.seen(false, cx);
            assert!(w.replacing.is_none() && w.freshness.is_stale());
            w.seen(true, cx);
        });
        // Both pages must be available before the refresh, and immediately
        // after it, before rendering can request either page.
        wall.update(cx, |w, _| {
            assert!(w.row(99).is_some() && w.row(100).is_some());
        });
        let swaps = Rc::new(Cell::new(0));
        let count = swaps.clone();
        let _ready = cx.update(|_, cx| {
            cx.subscribe(&wall, move |wall, _: &WallReady, cx| {
                let w = wall.read(cx);
                for number in [0, 1] {
                    assert!(matches!(w.pages.get(&number), Some(Page::Ready { .. })));
                }
                assert!(!w.replace_again);
                count.set(count.get() + 1);
            })
        });
        fake.library_revision.store(4, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(artwork(3));
            cx.emit(artwork(4));
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |w| w.library_revision == 4);
        assert_eq!(swaps.get(), 1);
        wall.read_with(cx, |w, _| {
            assert!(w.replacing.is_none() && !w.replace_again);
            assert_eq!(w.epoch, epoch + 1);
        });
    }

    #[gpui::test]
    fn scrolling_during_refresh_loads_the_new_viewport(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        cx.simulate_resize(size(px(1100.), px(900.)));
        until(&wall, &fake, cx, |w| read(w) == PAGES);
        let (release, hold) = tokio::sync::oneshot::channel();
        *fake
            .hold_locate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((String::new(), hold));
        fake.library_revision.store(2, Ordering::SeqCst);
        let epoch = wall.update(cx, |w, cx| {
            w.jump(200);
            w.schedule_replace(cx);
            w.epoch
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        while fake
            .hold_locate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            assert!(
                Instant::now() < deadline,
                "the refresh never located its anchor"
            );
            cx.run_until_parked();
            std::thread::yield_now();
        }
        wall.update(cx, |w, cx| {
            w.jump(595);
            w.pages.remove(&6);
            w.fetch_page(6, cx);
            assert_eq!(w.pages_in_flight, 1);
            w.schedule_replace(cx);
            assert!(w.replace_again);
        });
        let _ready = cx.update(|_, cx| {
            cx.subscribe(&wall, |wall, _: &WallReady, cx| {
                let w = wall.read(cx);
                for number in [5, 6] {
                    assert!(matches!(w.pages.get(&number), Some(Page::Ready { .. })));
                }
            })
        });
        let _ = release.send(());
        until(&wall, &fake, cx, |w| w.library_revision == 2);
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |w| w.replacing.is_none());
        wall.read_with(cx, |w, _| {
            assert_eq!(w.epoch, epoch + 2);
            assert!(!w.replace_again);
        });
    }

    /// The rows that are on their way may be from before the cover.
    #[gpui::test]
    fn artwork_is_not_missed_while_the_wall_opens(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};

        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        assert!(!wall.read_with(cx, |wall, _| wall.open || wall.tracks_changes()));
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Artwork],
            })));
        });
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |wall| {
            fake.asked_opens("artists.list") == 2 && wall.replacing.is_none()
        });
        // Once is enough, also where the server still says the same.
        draw(&wall, &fake, 5, cx);
        cx.executor().advance_clock(Duration::from_secs(5));
        draw(&wall, &fake, 5, cx);
        assert_eq!(fake.asked_opens("artists.list"), 2);
    }

    #[gpui::test]
    fn wall_waits_for_projection_when_durable_write_keeps_catalog_revision_unchanged(
        cx: &mut gpui::TestAppContext,
    ) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};

        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        assert_eq!(fake.asked_opens("artists.list"), 1);

        // Durable write commits at library_revision = 2 while projected
        // catalog_revision is still 1.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Membership, LibraryChange::Metadata],
            })));
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        draw(&wall, &fake, 3, cx);
        assert_eq!(fake.asked_opens("artists.list"), 1);

        // Background projection commits at catalog_revision = 2 -> single refresh.
        fake.catalog_revision.store(2, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 3,
                catalog_revision: 2,
                changed: vec![LibraryChange::Metadata],
            })));
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |wall| {
            wall.revision == 2 && wall.replacing.is_none()
        });
        assert_eq!(fake.asked_opens("artists.list"), 2);
    }

    #[gpui::test]
    #[allow(clippy::expect_used)]
    fn missing_cover_is_fetched_again_after_a_refresh(cx: &mut gpui::TestAppContext) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let art = Id::from_bytes([42; 16]);
        let good = Id::from_bytes([43; 16]);
        let fake = Fake {
            images: vec![art, good],
            ..Default::default()
        };
        let rt = crate::net::rt();
        let listener = rt
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind image server");
        let endpoint = listener.local_addr().expect("image server address");
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        let (hold, held) = std::sync::mpsc::channel();
        let _server = covers::AbortOnDrop::new(rt.spawn(async move {
            let good_path = format!("/{}/", ritornel_contract::ImageId::from(good));
            while let Ok((stream, _)) = listener.accept().await {
                let mut socket = BufReader::new(stream);
                let mut line = String::new();
                socket.read_line(&mut line).await?;
                let good = line.contains(&good_path);
                line.clear();
                while socket.read_line(&mut line).await? > 0 && line != "\r\n" {
                    line.clear();
                }
                if good {
                    hold.send(socket.into_inner()).expect("hold image request");
                } else {
                    count.fetch_add(1, Ordering::SeqCst);
                    let response =
                        b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx";
                    socket.get_mut().write_all(response).await?;
                }
            }
            Ok::<_, std::io::Error>(())
        }));

        let session = || Net::satellite(fake.client(), true).with_art(endpoint, vec![256]);
        let (wall, cx) = wall(session(), cx);
        let missing = |wall: &Wall| wall.covers.missing.iter().any(|(id, _)| *id == art);
        until(&wall, &fake, cx, missing);
        draw(&wall, &fake, 3, cx);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let mut pending = held
            .recv_timeout(Duration::from_secs(5))
            .expect("pending cover");

        fake.catalog_revision.store(2, Ordering::SeqCst);
        wall.update(cx, |wall, cx| wall.heard_library(2, cx));
        until(&wall, &fake, cx, |wall| {
            wall.revision == 2 && missing(wall) && requests.load(Ordering::SeqCst) == 2
        });

        // Finish the original request across the refresh. A replacement request gets no answer.
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode_image(&image::RgbImage::new(16, 16))
            .expect("encode cover");
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            jpeg.len()
        );
        rt.block_on(async {
            pending.write_all(header.as_bytes()).await?;
            pending.write_all(&jpeg).await
        })
        .expect("answer original request");
        until(&wall, &fake, cx, |wall| wall.covers.image(good).is_some());

        // The loader may be late, and sees only the latest list. One without the cover,
        // which this request comes from, has to reach it before the cover is let go:
        // the wall itself lets go of none until frames after it last wanted it.
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |wall, cx| wall.resume(cx));
        until(&wall, &fake, cx, |wall| {
            missing(wall) && requests.load(Ordering::SeqCst) == 3
        });

        // After eviction the same cover decodes from the compressed cache on resume.
        wall.update(cx, |wall, cx| {
            wall.covers.drain(None, cx);
            wall.resume(cx);
        });
        until(&wall, &fake, cx, |wall| {
            wall.covers.image(good).is_some()
                && missing(wall)
                && requests.load(Ordering::SeqCst) == 4
        });
        assert!(held.try_recv().is_err());

        wall.update(cx, |wall, cx| wall.start(Arc::new(session()), cx));
        until(&wall, &fake, cx, |wall| {
            missing(wall) && requests.load(Ordering::SeqCst) == 5
        });
    }

    #[gpui::test]
    fn type_to_find_during_catalog_change_defers_jump_until_refresh(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, _link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        assert_eq!(fake.asked_opens("artists.list"), 1);

        fake.catalog_revision.store(2, Ordering::SeqCst);
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(500);
        // Hold a refresh slot open so `ask()` settles before `replace()` advances `wall.revision`.
        wall.update(cx, |wall, _| wall.replacing = Some(gpui::Task::ready(())));
        wall.update_in(cx, |wall, window, cx| {
            wall.typed = "Invented Artist 0500".into();
            wall.ask(window, cx);
        });
        until(&wall, &fake, cx, |wall| wall.pending_jump);
        draw(&wall, &fake, 1, cx);

        wall.read_with(cx, |wall, _| {
            assert!(wall.pending_jump);
            assert!(wall.replace_again);
            assert_eq!(wall.revision, 1);
            assert_eq!(wall.top, 0.);
            assert_eq!(
                wall.selected.as_ref().map(|s| (s.index, s.revision)),
                Some((500, 2))
            );
        });
        wall.update(cx, |wall, _| assert!(wall.reach(600.).is_none()));
        wall.update_in(cx, |wall, window, cx| {
            wall.step(layout::Step::Right, window, cx);
        });
        wall.read_with(cx, |wall, _| {
            assert!(wall.pending_jump);
            assert_eq!(wall.top, 0.);
            assert_eq!(
                wall.selected.as_ref().map(|s| (s.index, s.revision)),
                Some((500, 2))
            );
        });

        wall.update(cx, |wall, cx| {
            wall.replacing = None;
            wall.replace_again = false;
            wall.replace(PAGE_RETRIES, cx);
        });
        until(&wall, &fake, cx, |wall| {
            wall.revision == 2 && wall.replacing.is_none()
        });
        draw(&wall, &fake, 1, cx);

        wall.read_with(cx, |wall, _| {
            assert!(!wall.pending_jump);
            assert_eq!(wall.revision, 2);
            assert!(wall.top > 0.);
            assert_eq!(
                wall.selected.as_ref().map(|s| (s.index, s.revision)),
                Some((500, 2))
            );
        });
        wall.update(cx, |wall, _| {
            let top = wall.top;
            assert_eq!(wall.reach(600.).map(|(_, index, _)| index), Some(500));
            assert_eq!(
                wall.top, top,
                "opening a typed match should not nudge the wall"
            );
        });
        wall.update_in(cx, |wall, window, cx| {
            wall.step(layout::Step::Right, window, cx);
        });
        wall.read_with(cx, |wall, _| {
            assert_eq!(
                wall.selected.as_ref().map(|s| (s.index, s.revision)),
                Some((501, 2))
            );
        });
    }

    #[gpui::test]
    fn year_type_to_find_uses_fetched_row_year_when_sections_are_stale(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        fake.album_year.store(2015, Ordering::SeqCst);
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(500);
        let (wall, _link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |wall, cx| {
            let by_year = ALBUM_ORDERS
                .iter()
                .find(|o| o.key == SortKey::Year)
                .cloned();
            wall.reset(WallKind::Albums, by_year.unwrap_or(BY_ARTIST), cx);
            wall.open(cx);
        });
        until(&wall, &fake, cx, |wall| wall.open && read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);

        wall.update_in(cx, |wall, window, cx| {
            wall.typed = "2015".into();
            wall.ask(window, cx);
        });
        until(&wall, &fake, cx, |wall| wall.selected.is_some());

        wall.read_with(cx, |wall, _| {
            assert!(wall.shown.as_ref().is_some_and(|(_, m)| m.is_some()));
            assert_eq!(
                wall.selected.as_ref().map(|s| (s.index, s.revision)),
                Some((500, 1))
            );
            assert!(wall.top > 0.);
        });
    }

    #[gpui::test]
    fn song_jump_reads_a_distant_page_and_opens_the_exact_track(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(500);
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| w.collection(WallKind::Songs, cx));
        until(&wall, &fake, cx, |w| w.open && w.totals.len() == 3);
        draw(&wall, &fake, 1, cx);
        let opened = Rc::new(Cell::new(None));
        let observed = opened.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&wall, move |_, e: &OpenSong, _| observed.set(Some(e.track)))
        });
        wall.update_in(cx, |w, window, cx| {
            assert_eq!(w.shape(), Shape::List);
            assert_eq!(w.loaded_rows(), PAGE);
            w.typed = "Tune 0500".into();
            w.ask(window, cx);
        });
        until(&wall, &fake, cx, |w| {
            w.selected.is_some() && w.pages.contains_key(&5)
        });
        draw(&wall, &fake, 1, cx);
        let before = wall.read_with(cx, |w, _| w.top);
        assert!(before > 20000.);
        assert!(cx.debug_bounds("song-500").is_some());
        wall.update_in(cx, |w, window, cx| {
            w.step(layout::Step::Down, window, cx);
            w.open_selected(window, cx);
            assert_eq!(before, w.top);
        });
        assert_eq!(opened.get(), Some(Id::from_bytes(502_u128.to_be_bytes())));
        let visit = wall.update(cx, |w, cx| {
            let v = w.leave(cx);
            w.collection(WallKind::Artists, cx);
            v
        });
        until(&wall, &fake, cx, |w| w.open);
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(501);
        wall.update(cx, |w, cx| w.restore(&visit, cx));
        until(&wall, &fake, cx, |w| w.open && w.selected.is_some());
        wall.read_with(cx, |w, _| {
            assert_eq!(w.kind, WallKind::Songs);
            assert_eq!(w.selected.as_ref().map(|s| s.id), opened.get());
        });
    }

    #[gpui::test]
    fn combined_filters_pin_one_clock_per_read(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};
        let fake = Fake::default();
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |w| w.open);
        wall.update(cx, |w, cx| {
            w.reset(WallKind::Albums, BY_ARTIST, cx);
            w.rules = Rules::default()
                .toggle(Rule::Added(30), 123)
                .toggle(Rule::Played(7), 999)
                .toggle(Rule::Stars(80), 1000);
            w.open(cx);
        });
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        let first = wall.read_with(cx, |w, _| w.rules.instant());
        assert!(first.is_some_and(|t| t > 123));
        let initial_calls = fake
            .queries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        wall.update(cx, |w, _| w.jump(200));
        fake.library_revision.store(2, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                catalog_revision: 1,
                library_revision: 2,
                changed: vec![LibraryChange::Ratings],
            })))
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |w| {
            w.library_revision == 2 && read(w) == PAGES
        });
        let calls = fake
            .queries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(calls.iter().any(|(name, _)| name == "albums.locate"));
        let next = wall.read_with(cx, |w, _| w.rules.instant());
        assert!(next >= first);
        for (i, (name, params)) in calls.iter().enumerate() {
            if !name.starts_with("albums.") || params.get("limit") == Some(&json!(0)) {
                continue;
            }
            let cutoff = if i < initial_calls { first } else { next };
            assert_eq!(params.get("asOfAtMs"), Some(&json!(cutoff)), "{name}");
            assert_eq!(
                params
                    .pointer("/filter/where/of")
                    .and_then(Value::as_array)
                    .map(Vec::len),
                Some(3)
            );
        }
    }

    #[gpui::test]
    fn artist_search_keeps_text_found_in_the_heading(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| w.by_release(RecordType::Ep, cx));
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        let search = cx
            .debug_bounds("find-filter")
            .unwrap_or_else(|| unreachable!());
        cx.simulate_click(search.center(), gpui::Modifiers::none());
        wall.update(cx, |w, cx| {
            let (field, _) = w.filter_search.as_ref().unwrap_or_else(|| unreachable!());
            field.update(cx, |f, cx| {
                f.fill("art", cx);
                cx.emit(crate::input::FieldEvent::Changed("art".into()));
            });
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        until(&wall, &fake, cx, |w| w.panel.artist_request.is_none());
        let queries = fake
            .queries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(queries.iter().any(|(method, params)| {
            method == "artists.list" && params.get("text").and_then(Value::as_str) == Some("art")
        }));
    }

    #[gpui::test]
    fn filter_search_survives_edits_and_disappears_offline(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| w.by_release(RecordType::Ep, cx));
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        let at = cx
            .debug_bounds("find-filter")
            .unwrap_or_else(|| unreachable!())
            .center();
        cx.simulate_click(at, gpui::Modifiers::none());
        wall.update_in(cx, |w, window, cx| {
            assert!(w.filter_typing(window, cx));
            let (field, _) = w.filter_search.as_ref().unwrap_or_else(|| unreachable!());
            field.update(cx, |f, cx| f.fill("30", cx));
            w.edit(&Choice::Filter(Some(Rule::Added(30))), cx);
        });
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        let link = wall.read_with(cx, |w, _| w.link.clone());
        link.update(cx, |link, _| {
            link.state = State::Away {
                why: Why::Failed,
                message: None,
                data_dir: None,
            };
        });
        wall.update(cx, |w, cx| {
            let (field, _) = w.filter_search.as_ref().unwrap_or_else(|| unreachable!());
            assert_eq!(field.read(cx).text().as_ref(), "30");
            w.end(cx);
            assert!(!w.close_filters(cx));
            assert_eq!(w.panel_height(), 0.);
        });
        draw(&wall, &fake, 1, cx);
        assert!(cx.debug_bounds("library-filters").is_none());
        assert!(cx.debug_bounds("filter-done").is_none());
    }

    #[gpui::test]
    fn returning_from_grid_preserves_a_list_anchor_inside_a_grid_line(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        wall.update(cx, |w, cx| w.edit(&Choice::Display(Style::List), cx));
        draw(&wall, &fake, 1, cx);
        let original = wall.update(cx, |w, cx| {
            w.jump(503);
            let saved = w.leave(cx);
            w.edit(&Choice::Display(Style::CompactGrid), cx);
            saved
        });
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |w, cx| w.restore(&original, cx));
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |w, _| {
            assert_eq!(w.style, Style::List);
            assert_eq!(w.top, original.top);
            assert_eq!(
                w.anchor().map(|a| a.subject),
                original.anchor.map(|a| a.subject)
            );
        });
    }

    #[gpui::test]
    fn list_uses_the_same_width_as_the_grid(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        cx.simulate_resize(size(px(1400.), px(900.)));
        wall.update(cx, |w, cx| w.collection(WallKind::Albums, cx));
        until(&wall, &fake, cx, |w| w.open);
        for style in [Style::Grid, Style::List, Style::CompactList] {
            wall.update(cx, |w, cx| w.edit(&Choice::Display(style), cx));
            draw(&wall, &fake, 1, cx);
            wall.read_with(cx, |w, _| {
                let layout = w.layout.as_ref().unwrap_or_else(|| unreachable!());
                assert_eq!(layout.style, style);
                assert_eq!((w.gutter, layout.width), (40., 1320.));
            });
        }
    }

    #[gpui::test]
    fn list_density_preserves_the_anchor_without_a_reread(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |w, cx| {
            w.jump(500);
            let (items, choices) = w.header_items(HeaderMenu::Order);
            assert_eq!(items.len(), choices.len() + 1);
            assert_eq!(
                items
                    .iter()
                    .filter(|i| matches!(
                        i,
                        crate::platform::MenuItem::Action { checked: true, .. }
                    ))
                    .count(),
                2
            );
            w.edit(&Choice::Display(Style::List), cx);
        });
        draw(&wall, &fake, 1, cx);
        for style in [Style::CompactList, Style::CompactGrid, Style::Grid] {
            let (i, screen) = wall.update(cx, |w, cx| {
                let anchor = w.anchor().unwrap_or_else(|| unreachable!());
                w.edit(&Choice::Display(style), cx);
                (anchor.index, anchor.screen)
            });
            draw(&wall, &fake, 1, cx);
            wall.read_with(cx, |w, _| {
                let layout = w.layout.as_ref().unwrap_or_else(|| unreachable!());
                assert_eq!(layout.style, style);
                assert_eq!(HEADER + layout.y_of(i) - w.top, screen);
                let art = w.art_bounds(i).unwrap_or_else(|| unreachable!());
                assert_eq!(art.size.width, px(layout.side));
                assert!(layout.side >= style.side() && layout.side <= style.max_side());
            });
        }
        assert_eq!(fake.asked_opens("artists.list"), 1);
    }

    #[gpui::test]
    fn play_count_change_updates_songs_at_the_same_catalog_revision(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};
        let fake = Fake::default();
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| w.collection(WallKind::Songs, cx));
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        fake.library_revision.store(2, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                catalog_revision: 1,
                library_revision: 2,
                changed: vec![LibraryChange::Stats],
            })))
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |w| {
            w.library_revision == 2 && w.replacing.is_none()
        });
        wall.read_with(cx, |w, _| assert_eq!(w.revision, 1));
    }

    /// Each row of songs says how often it was played, in whatever order they are.
    #[gpui::test]
    fn songs_out_of_sight_are_read_again_when_one_was_played(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::{Event, LibraryChange, LibraryEvent};
        let fake = Fake::default();
        fake.stamped.store(true, Ordering::SeqCst);
        fake.library_revision.store(10, Ordering::SeqCst);
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |wall, cx| wall.collection(WallKind::Songs, cx));
        let jump = |index, cx: &mut gpui::VisualTestContext| {
            wall.update(cx, |wall, cx| {
                wall.jump(index);
                cx.notify();
            });
        };
        let plays = |index, cx: &mut gpui::VisualTestContext| {
            wall.update(cx, |wall, _| match wall.entry(index)? {
                Row::Song(song) => Some(song.play_count),
                Row::Tile(_) => None,
            })
        };
        until(&wall, &fake, cx, |wall| {
            wall.kind == WallKind::Songs && read(wall) > 0
        });
        assert!(wall.read_with(cx, |wall, _| wall.order.key != SortKey::Plays));
        jump(550, cx);
        draw(&wall, &fake, 5, cx);
        assert_eq!(plays(550, cx), Some(10));
        jump(0, cx);
        draw(&wall, &fake, 5, cx);

        fake.library_revision.store(11, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                catalog_revision: 1,
                library_revision: 11,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |wall| {
            wall.library_revision == 11 && wall.replacing.is_none()
        });

        // Until the page is there again, no row says what it said before.
        *lock(&fake.held) = Some(Vec::new());
        jump(550, cx);
        wait_for(&wall, cx, "asked for the page on screen", |_| {
            fake.held().contains(&500)
        });
        assert_eq!(plays(550, cx), None);
        while !fake.held().is_empty() {
            fake.let_go(0);
        }
        *lock(&fake.held) = None;
        draw(&wall, &fake, 5, cx);
        assert_eq!(plays(550, cx), Some(11));
    }

    #[gpui::test]
    fn opening_a_filtered_copy_keeps_the_group_selected(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        let net = wall
            .read_with(cx, |w, _| w.session_net())
            .unwrap_or_else(|| unreachable!());
        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(net)));
        wall.update(cx, |w, cx| w.collection(WallKind::Albums, cx));
        until(&wall, &fake, cx, |w| w.open && read(w) > 0);
        let opened = Rc::new(Cell::new(None));
        let heard = opened.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&wall, move |_, event: &OpenAlbum, _| {
                heard.set(Some((event.row.subject, event.row.destination())));
            })
        });
        let tile = albums(0, 1).remove(0);
        let group = Subject::Album(tile.album);
        let copy = AlbumRef::Release {
            id: tile.shown_release_id.unwrap_or_else(|| unreachable!()),
        };
        let mut expected = Vec::new();
        for album in [tile.album, copy] {
            let target = Subject::Album(album);
            if album == copy {
                wall.update(cx, |w, cx| {
                    w.panel.lists = ritornel_contract::ListSupport::all();
                    w.edit(&Choice::Filter(Some(Rule::NeedsReview)), cx);
                });
                until(&wall, &fake, cx, |w| w.open && w.total == 7);
            }
            draw(&wall, &fake, 1, cx);
            let actions = ["Play", "Play Next", "Play Last", "Shuffle"];
            wall.update(cx, |w, cx| {
                let row = w.row(0).unwrap_or_else(|| unreachable!());
                for action in actions {
                    crate::menu::act(w, &row, action, cx);
                }
            });
            let requests = || {
                fake.queries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .filter(|(method, _)| method == "albums.get")
                    .map(|(_, params)| params["ref"].clone())
                    .collect::<Vec<_>>()
            };
            expected.extend(actions.map(|_| json!(album)));
            until(&wall, &fake, cx, |_| requests().len() >= expected.len());
            assert_eq!(requests(), expected);
            let art = wall
                .read_with(cx, |w, _| w.art_bounds(0))
                .unwrap_or_default();
            cx.simulate_click(art.center(), gpui::Modifiers::none());
            assert_eq!(opened.take(), Some((group, target)));
            wall.update_in(cx, |w, window, cx| {
                w.step(layout::Step::Right, window, cx);
                w.open_selected(window, cx);
                let visit = w.leave(cx);
                w.restore(&visit, cx);
                assert_eq!(w.selected.as_ref().map(|s| s.subject), Some(group));
                assert_eq!(w.index_of(group), Some(0));
            });
            assert_eq!(opened.take(), Some((group, target)));
        }
    }

    #[gpui::test]
    fn identification_refreshes_counts_but_only_reloads_a_match_list(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::link::CreditsChanged;
        let fake = Fake::default();
        let (wall, link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| w.collection(WallKind::Albums, cx));
        until(&wall, &fake, cx, |w| w.open);
        wall.update(cx, |w, cx| {
            w.panel.lists = ritornel_contract::ListSupport::all();
            w.toggle_filters(cx);
            w.panel.snap = true;
        });
        let count = |w: &Wall, rule| {
            w.counts
                .values
                .get(&Rules::default().toggle(rule, 0))
                .copied()
        };
        until(&wall, &fake, cx, |w| {
            count(w, Rule::Unmatched) == Some(10) && count(w, Rule::NeedsReview) == Some(7)
        });
        draw(&wall, &fake, 1, cx);
        assert!(cx.debug_bounds("Match · Needs review").is_some());
        let opens = fake.asked_opens("albums.list");
        fake.library_revision.store(2, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(CreditsChanged {
                identification: Some(2),
            })
        });
        until(&wall, &fake, cx, |w| count(w, Rule::Unmatched) == Some(12));
        assert!(wall.read_with(cx, |w, _| w.replacing.is_none()));
        assert_eq!(fake.asked_opens("albums.list"), opens);
        wall.update(cx, |w, cx| {
            w.edit(&Choice::Filter(Some(Rule::Unmatched)), cx)
        });
        until(&wall, &fake, cx, |w| w.open && w.total == 12);
        fake.library_revision.store(3, Ordering::SeqCst);
        link.update(cx, |_, cx| {
            cx.emit(CreditsChanged {
                identification: Some(3),
            })
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |w| {
            w.open && w.total == 13 && w.replacing.is_none()
        });
        assert_eq!(wall.read_with(cx, |w, _| w.library_revision), 3);
    }

    #[gpui::test]
    fn artist_filters_follow_the_visit(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        assert!(cx.debug_bounds("library-filters").is_none());
        wall.update(cx, |w, cx| {
            assert_eq!(w.orders(), &[BY_NAME]);
            w.panel.lists = ritornel_contract::ListSupport::all();
            w.toggle_filters(cx);
            w.panel.snap = true;
        });
        until(&wall, &fake, cx, |w| w.counts.values.len() == 8);
        draw(&wall, &fake, 1, cx);
        for label in ["Listening · Never played", "Total plays · 100 or more"] {
            assert!(cx.debug_bounds(label).is_some(), "{label}");
        }
        assert!(cx.debug_bounds("Listening · Last 30 days").is_none());
        wall.update(cx, |w, cx| {
            w.edit(&Choice::Filter(Some(Rule::Plays(100))), cx);
            w.edit(&Choice::Filter(Some(Rule::During(2024, None))), cx);
            w.edit(&Choice::Order(BY_PLAYS), cx);
        });
        until(&wall, &fake, cx, |w| w.open);
        let visit = wall.update(cx, |w, cx| {
            let visit = w.leave(cx);
            w.collection(WallKind::Albums, cx);
            visit
        });
        until(&wall, &fake, cx, |w| w.open);
        wall.update(cx, |w, cx| w.restore(&visit, cx));
        until(&wall, &fake, cx, |w| w.open);
        wall.read_with(cx, |w, _| {
            assert_eq!(w.kind, WallKind::Artists);
            assert!(!visit.all_artists());
            assert!(w.filters_open && w.tile_plays());
            assert_eq!(w.query().sort, SortKey::Plays);
            assert!(matches!(
                w.query().filter.map(|f| f.predicate),
                Some(Predicate::PlayedDuring {
                    year: 2024,
                    month: None,
                    at_least: Some(100)
                })
            ));
        });
        wall.update(cx, |w, cx| {
            w.reveal(Id::from_bytes([12; 16]), cx);
            assert!(w.visit().all_artists());
            w.panel.lists = ritornel_contract::ListSupport::for_version(18);
            w.collection(WallKind::Artists, cx);
            w.edit(&Choice::Order(BY_PLAYS), cx);
            assert_eq!(w.order, BY_NAME);
            assert!(!w.filters_open);
        });
    }

    #[gpui::test]
    fn new_hub_quick_filters_are_listening_first(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| {
            w.collection(WallKind::Albums, cx);
            w.panel.lists = ritornel_contract::ListSupport::all();
            w.toggle_filters(cx);
        });
        // Three choices in each listening group and two under Match.
        until(&wall, &fake, cx, |w| w.open && w.counts.values.len() == 11);
        draw(&wall, &fake, 1, cx);
        for label in [
            "Listening · Never played",
            "Total plays · 10 or more",
            "Match · Needs review",
            "Match · Unmatched",
        ] {
            assert!(cx.debug_bounds(label).is_some(), "{label}");
        }
        assert!(cx.debug_bounds("Song rating · 5 stars").is_none());
        wall.update(cx, |w, cx| {
            let old = w.loaded_rows();
            w.edit(&Choice::Filter(Some(Rule::Heard(false))), cx);
            assert_eq!(old, w.loaded_rows());
            assert!(w.panel.pending.is_some());
            assert!(w.anchor().is_none());
            assert!(w.reach(w.viewport).is_none());
            let pending = w.panel.pending;
            w.edit(&Choice::Filter(Some(Rule::Heard(true))), cx);
            assert_eq!(pending, w.panel.pending);
        });
        until(&wall, &fake, cx, |w| w.open && w.panel.pending.is_none());
        assert!(wall.read_with(cx, |w, _| w.rules.active().eq([Rule::Heard(true)])));
    }

    #[gpui::test]
    fn filtered_pages_and_positions_share_one_query(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| w.by_release(RecordType::Ep, cx));
        until(&wall, &fake, cx, |w| {
            w.open
                && w.loaded_rows() == 600
                && w.counts.values.len() == 12
                && w.totals.contains_key(&WallKind::Albums)
        });
        draw(&wall, &fake, 1, cx);
        wall.update_in(cx, |w, window, cx| {
            assert_eq!(w.count(), "600 of 1,000 albums");
            assert_eq!(
                w.counts
                    .values
                    .get(&Rules::default().toggle(Rule::Type(RecordType::Ep), 1)),
                Some(&600)
            );
            w.jump(200);
            w.step(layout::Step::Right, window, cx);
            let top = w.top;
            w.reach(w.viewport).unwrap_or_else(|| unreachable!());
            assert_eq!(w.top, top);
            // As a change heard does: `replace` alone leaves nothing to wait for.
            w.schedule_replace(cx);
            assert!(w.replacing.is_some());
        });
        until(&wall, &fake, cx, |w| w.replacing.is_none());
        let calls = fake
            .queries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(calls.iter().any(|(m, _)| m == "albums.locate"));
        for (_, params) in calls {
            if params.get("limit") != Some(&json!(0)) {
                assert_eq!(params.pointer("/filter/where/kind"), Some(&json!("ep")));
            }
        }
        wall.update(cx, |w, cx| {
            w.edit(&Choice::Filter(Some(Rule::Type(RecordType::Other))), cx)
        });
        until(&wall, &fake, cx, |w| w.open && w.total == 0);
        draw(&wall, &fake, 1, cx);
        assert!(cx.debug_bounds("filter-Clear").is_some());
        assert_eq!(wall.read_with(cx, |w, _| w.total), 0);
        wall.update(cx, |w, cx| w.edit(&Choice::Filter(None), cx));
        until(&wall, &fake, cx, |w| w.open && w.total == ROWS as usize);
    }

    #[gpui::test]
    fn visit_follows_both_rows_after_reordering(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        let year = ALBUM_ORDERS
            .iter()
            .find(|o| o.key == SortKey::Year)
            .cloned();
        wall.update(cx, |w, cx| {
            w.reset(WallKind::Albums, year.unwrap_or(BY_ARTIST), cx);
            w.open(cx);
        });
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        let visit = wall.update_in(cx, |w, window, cx| {
            w.jump(200);
            w.step(layout::Step::Right, window, cx);
            w.step(layout::Step::Right, window, cx);
            let visit = w.leave(cx);
            w.collection(WallKind::Artists, cx);
            visit
        });
        let anchor = visit
            .anchor
            .unwrap_or_else(|| unreachable!("saved top row"));
        let selected = visit
            .selected
            .as_ref()
            .unwrap_or_else(|| unreachable!("arrow target"));
        assert_ne!(anchor.index, selected.index);
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        assert!(wall.read_with(cx, |w, _| w.index_of(selected.subject).is_none()));

        fake.rotate_albums.store(true, Ordering::SeqCst);
        fake.catalog_revision.store(2, Ordering::SeqCst);
        for (subject, index) in [
            (anchor.subject, anchor.index),
            (selected.subject, selected.index),
        ] {
            let Subject::Album(AlbumRef::ReleaseGroup { id }) = subject else {
                unreachable!("album tile");
            };
            fake.locate_for
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id.to_string(), Some(index as u64 + 300));
        }
        wall.update(cx, |w, cx| w.restore(&visit, cx));
        until(&wall, &fake, cx, |w| {
            w.open && w.revision == 2 && read(w) == PAGES
        });
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |w, _| {
            assert_eq!(w.order.key, SortKey::Year);
            let layout = w.layout.as_ref().unwrap_or_else(|| unreachable!("layout"));
            let screen = HEADER + layout.y_of(anchor.index + 300) - w.top;
            assert!((screen - anchor.screen).abs() < 0.5);
            assert_eq!(w.index_of(selected.subject), Some(selected.index + 300));
            assert_eq!(
                w.reach(w.viewport).map(|(row, i, _)| (row.subject, i)),
                Some((selected.subject, selected.index + 300))
            );
        });
    }

    #[gpui::test]
    fn reveal_during_catalog_change_defers_until_refresh(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, _link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);

        let mut id = [0; 16];
        id[..8].copy_from_slice(&500u64.to_be_bytes());
        let artist = Id::from_bytes(id);
        let anchor_id = Id::from_bytes([0; 16]);
        let artist_wire = ritornel_contract::ArtistId::from(artist).to_string();
        let anchor_wire = ritornel_contract::ArtistId::from(anchor_id).to_string();
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel();
        fake.catalog_revision.store(2, Ordering::SeqCst);
        {
            let mut map = fake
                .locate_for
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(anchor_wire.clone(), Some(10));
            map.insert(artist_wire.clone(), Some(500));
        }
        *fake
            .hold_locate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((artist_wire, hold_rx));

        // First locate stays blocked across `replace()` so the refresh bumps epoch first.
        wall.update(cx, |wall, cx| wall.reveal(artist, cx));
        cx.run_until_parked();
        wall.update(cx, |wall, cx| wall.replace(PAGE_RETRIES, cx));
        let began = Instant::now();
        while !wall.read_with(cx, |wall, _| wall.revision == 2 && wall.replacing.is_none()) {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "refresh did not finish before blocked locate"
            );
            cx.run_until_parked();
            std::thread::yield_now();
        }
        let _ = hold_tx.send(());
        until(&wall, &fake, cx, |wall| {
            wall.revision == 2
                && wall.replacing.is_none()
                && (wall.reveal_at.is_some() || wall.top > 0.)
        });
        draw(&wall, &fake, 1, cx);

        wall.read_with(cx, |wall, _| {
            assert!(wall.layout.is_some());
            if let Some(layout) = wall.layout.as_ref() {
                let anchor_y = layout.y_of(10);
                let target_y = layout.y_of(500);
                assert!(target_y > anchor_y + 1000.);
                assert_eq!(wall.revision, 2);
                assert!(wall.reveal.is_none());
                assert!(wall.reveal_at.is_none());
                assert!(
                    wall.top > HEADER + anchor_y + 500.,
                    "top {} must jump to row 500 ({}), not anchor 10 ({})",
                    wall.top,
                    target_y,
                    anchor_y
                );
            }
        });

        // A refresh asked from the top, its anchor row 0 found at 10 only
        // after a draw has revealed row 500: the reveal stands.
        wall.update(cx, |wall, _| wall.top = 0.);
        draw(&wall, &fake, 1, cx);
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel();
        *fake
            .hold_locate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((anchor_wire, hold_rx));
        let (reveals, epoch) = wall.read_with(cx, |wall, _| (wall.moved, wall.epoch));
        wall.update(cx, |wall, cx| wall.replace(PAGE_RETRIES, cx));
        wall.update(cx, |wall, cx| wall.reveal(artist, cx));
        let began = Instant::now();
        while wall.read_with(cx, |wall, _| wall.moved == reveals) {
            assert!(began.elapsed() < Duration::from_secs(60), "never revealed");
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            std::thread::yield_now();
        }
        let revealed = wall.read_with(cx, |wall, _| wall.top);
        assert!(revealed > 0.);
        let _ = hold_tx.send(());
        until(&wall, &fake, cx, |wall| wall.epoch > epoch);
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |wall, _| {
            assert!(wall.pending_anchor.is_none());
            assert_eq!(
                wall.top, revealed,
                "the refresh scrolled back to its anchor"
            );
        });
    }

    #[test]
    fn returning_to_albums_uses_its_saved_order() {
        assert_eq!(saved_order(WallKind::Albums, "added").key, SortKey::Added);
        assert_eq!(saved_order(WallKind::Artists, "year").key, SortKey::Name);
        assert_eq!(
            saved_order(WallKind::Albums, "unknown").key,
            SortKey::Artist
        );
    }

    #[test]
    fn separators_are_not_menu_choices() {
        use crate::platform::MenuItem::{Action, Separator};
        let items = [
            Action {
                title: "Grid".into(),
                enabled: true,
                checked: false,
            },
            Separator,
            Action {
                title: "List".into(),
                enabled: true,
                checked: true,
            },
        ];
        assert_eq!(crate::menu::checked_action(&items), Some(1));
    }

    #[gpui::test]
    fn only_the_open_menu_reports_expanded(cx: &mut gpui::TestAppContext) {
        use gpui::Element as _;
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |_, _| {
            for menu in [
                HeaderMenu::Collection,
                HeaderMenu::Order,
                HeaderMenu::Filters,
            ] {
                for open in [
                    None,
                    Some(HeaderMenu::Collection),
                    Some(HeaderMenu::Order),
                    Some(HeaderMenu::Filters),
                ] {
                    let button = menu.button("Menu", open);
                    let mut node = Default::default();
                    button.write_a11y_info(&mut node);
                    assert_eq!(node.is_expanded(), Some(open == Some(menu)));
                }
            }
        });
    }

    #[gpui::test]
    fn open_filters_hold_the_title_count_and_panel_still(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| {
            cx.set_reduce_motion(true);
            w.collection(WallKind::Albums, cx);
            w.panel.lists = ritornel_contract::ListSupport::all();
        });
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        let title = |cx: &mut gpui::VisualTestContext| {
            cx.debug_bounds("library-collection")
                .unwrap_or_else(|| unreachable!())
        };
        let expanded = title(cx);
        wall.update(cx, |w, cx| w.toggle_filters(cx));
        draw(&wall, &fake, 1, cx);
        let compact = title(cx);
        assert!(compact.size.width < expanded.size.width);
        let count = cx.debug_bounds("library-count");
        let panel = cx.debug_bounds("filter-done");
        assert!(count.is_some() && panel.is_some());
        let scroll = |cx: &mut gpui::VisualTestContext, by| {
            wall.update(cx, |w, cx| {
                w.scroll_by(
                    crate::elastic::Wheel::plain(by),
                    TouchPhase::Moved,
                    w.viewport,
                    Instant::now(),
                );
                cx.notify();
            });
            draw(&wall, &fake, 1, cx);
        };
        for distance in [12., 300., -500.] {
            scroll(cx, distance);
            assert_eq!(title(cx), compact);
            assert_eq!(cx.debug_bounds("library-count"), count);
            assert_eq!(cx.debug_bounds("filter-done"), panel);
        }
        wall.update(cx, |w, cx| w.toggle_filters(cx));
        draw(&wall, &fake, 1, cx);
        assert_eq!(title(cx), expanded);
        scroll(cx, COLLAPSE);
        assert_eq!(title(cx), compact);
        assert!(cx.debug_bounds("library-count").is_none());
    }

    #[gpui::test]
    fn toggling_filters_keeps_the_scrolled_album_against_the_strip(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| {
            cx.set_reduce_motion(true);
            w.collection(WallKind::Albums, cx);
        });
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |w, _| {
            w.jump(50);
            w.top += 30.;
        });
        draw(&wall, &fake, 1, cx);
        let position = |cx: &mut gpui::VisualTestContext| {
            wall.update(cx, |w, _| {
                let anchor = w.anchor().unwrap_or_else(|| unreachable!("scrolled"));
                let art = w.art_bounds(anchor.index).unwrap_or_else(|| unreachable!());
                (anchor.subject, art.origin.y - px(w.strip()))
            })
        };
        let start = position(cx);
        wall.update(cx, |w, cx| w.toggle_filters(cx));
        draw(&wall, &fake, 1, cx);
        assert_eq!(position(cx), start);
        assert!(cx.debug_bounds("library-count").is_some());

        let visit = wall.update(cx, |w, cx| {
            let visit = w.leave(cx);
            w.edit(&Choice::Display(Style::List), cx);
            visit
        });
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |w, cx| w.restore(&visit, cx));
        draw(&wall, &fake, 1, cx);
        assert_eq!(position(cx), start);

        wall.update(cx, |w, cx| w.toggle_filters(cx));
        draw(&wall, &fake, 1, cx);
        assert_eq!(position(cx), start);
        assert!(cx.debug_bounds("library-count").is_none());
    }

    #[test]
    fn wraps_title_skips_unbroken_words_and_wraps_spaceless_scripts() {
        assert!(!wraps_title("Supercalifragilistic"));
        assert!(!wraps_title("Fräuleinwunderüberraschung"));
        assert!(!wraps_title("Night\u{00A0}Trains"));
        // GPUI's line breaker has no dictionary for Thai, so wrapping splits mid-word.
        assert!(!wraps_title("เพลงกลางคืน"));
        assert!(wraps_title("Night Trains"));
        assert!(wraps_title("夜の電車"));
        assert!(wraps_title("カタカナ"));
    }

    #[gpui::test]
    fn disconnect_restores_large_header_and_reconnect_recollapses_in_place(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| {
            cx.set_reduce_motion(true);
            w.collection(WallKind::Albums, cx);
            w.panel.lists = ritornel_contract::ListSupport::all();
        });
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        let header = |cx: &mut gpui::VisualTestContext| {
            cx.debug_bounds("library-header-row")
                .unwrap_or_else(|| unreachable!())
        };
        let expanded = header(cx);

        wall.update(cx, |w, cx| w.toggle_filters(cx));
        draw(&wall, &fake, 1, cx);
        let compact = header(cx);
        assert!(compact.size.height < expanded.size.height);
        assert!(cx.debug_bounds("filter-done").is_some());
        let first_offset = wall.read_with(cx, |w, _| {
            w.art_bounds(0).unwrap_or_else(|| unreachable!()).origin.y - px(w.strip())
        });

        // Full disconnect (server stopped) at the top restores the large title
        // and hides the panel.
        let link = wall.read_with(cx, |w, _| w.link.clone());
        link.update(cx, |link, _| {
            link.state = State::Away {
                why: Why::Failed,
                message: None,
                data_dir: None,
            };
        });
        wall.update(cx, |w, cx| w.end(cx));
        draw(&wall, &fake, 1, cx);
        assert_eq!(header(cx), expanded);
        assert!(cx.debug_bounds("filter-done").is_none());

        // Reconnecting with Filters still open collapses again at the top.
        wall.update(cx, |w, cx| {
            w.start(Arc::new(Net::satellite(fake.client(), true)), cx);
        });
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        assert_eq!(header(cx), compact);
        assert!(cx.debug_bounds("filter-done").is_some());
        let reconnected_first = wall.read_with(cx, |w, _| {
            w.art_bounds(0).unwrap_or_else(|| unreachable!()).origin.y - px(w.strip())
        });
        assert_eq!(reconnected_first, first_offset);

        // Scrolled down, a full disconnect restores the large title and reconnecting keeps the row.
        wall.update(cx, |w, _| {
            w.jump(50);
            w.top += 30.;
        });
        draw(&wall, &fake, 1, cx);
        let position = |cx: &mut gpui::VisualTestContext| {
            wall.update(cx, |w, _| {
                let anchor = w.anchor().unwrap_or_else(|| unreachable!("scrolled"));
                let art = w.art_bounds(anchor.index).unwrap_or_else(|| unreachable!());
                (anchor.subject, art.origin.y - px(w.strip()))
            })
        };
        let scrolled = position(cx);
        link.update(cx, |link, _| {
            link.state = State::Away {
                why: Why::Failed,
                message: None,
                data_dir: None,
            };
        });
        wall.update(cx, |w, cx| w.end(cx));
        draw(&wall, &fake, 1, cx);
        assert_eq!(header(cx), expanded);
        assert!(cx.debug_bounds("filter-done").is_none());

        wall.update(cx, |w, cx| {
            w.start(Arc::new(Net::satellite(fake.client(), true)), cx);
        });
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        assert_eq!(header(cx), compact);
        assert!(cx.debug_bounds("filter-done").is_some());
        assert_eq!(position(cx), scrolled);
    }

    #[gpui::test]
    fn first_row_jump_and_reach_respect_open_filter_scroll_start(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| {
            cx.set_reduce_motion(true);
            w.collection(WallKind::Albums, cx);
            w.panel.lists = ritornel_contract::ListSupport::all();
        });
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |w, cx| w.toggle_filters(cx));
        draw(&wall, &fake, 1, cx);
        let rendered = wall.read_with(cx, |w, _| {
            w.art_bounds(0).unwrap_or_else(|| unreachable!("first row"))
        });

        // keep_in_view through reach must land at scroll_start immediately, before the next draw.
        wall.update(cx, |w, _| {
            let row = w.row(0).unwrap_or_else(|| unreachable!("row 0"));
            w.selected = Some(Selected {
                id: row.id,
                subject: row.subject,
                index: 0,
                epoch: w.epoch,
                revision: w.revision,
            });
            w.jump(50);
        });
        draw(&wall, &fake, 1, cx);
        let reached = wall.update(cx, |w, _| {
            w.reach(w.viewport)
                .unwrap_or_else(|| unreachable!("reach"))
                .2
        });
        assert_eq!(reached, rendered);
        draw(&wall, &fake, 1, cx);
        assert_eq!(wall.read_with(cx, |w, _| w.art_bounds(0)), Some(reached));

        // jump(0) followed by reach before the next draw must land at scroll_start too.
        wall.update(cx, |w, _| w.jump(50));
        draw(&wall, &fake, 1, cx);
        let jumped = wall.update(cx, |w, _| {
            w.jump(0);
            w.reach(w.viewport)
                .unwrap_or_else(|| unreachable!("reach"))
                .2
        });
        assert_eq!(jumped, rendered);
        draw(&wall, &fake, 1, cx);
        assert_eq!(wall.read_with(cx, |w, _| w.art_bounds(0)), Some(jumped));
    }

    #[gpui::test]
    fn artists_reserve_one_title_line_and_albums_reserve_two(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| w.collection(WallKind::Artists, cx));
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        let artists = wall.read_with(cx, |w, _| {
            w.layout.clone().unwrap_or_else(|| unreachable!("artists"))
        });

        wall.update(cx, |w, cx| w.collection(WallKind::Albums, cx));
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        let albums = wall.read_with(cx, |w, _| {
            w.layout.clone().unwrap_or_else(|| unreachable!("albums"))
        });

        assert_eq!(artists.style, Style::Grid);
        assert_eq!(albums.style, Style::Grid);
        assert!(!artists.plays && !albums.plays);
        assert_eq!(artists.side, albums.side);
        assert_eq!(artists.row_height - artists.side, 9. + 20. + 2. + 18.);
        assert_eq!(albums.row_height - albums.side, 9. + 2. * 20. + 2. + 18.);
    }

    #[gpui::test]
    fn overscroll_at_top_with_filters_open_holds_header_still(cx: &mut gpui::TestAppContext) {
        use ritornel_ui::elastic::{ScrollPhase, Wheel};
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| {
            cx.set_reduce_motion(true);
            w.collection(WallKind::Albums, cx);
            w.panel.lists = ritornel_contract::ListSupport::all();
        });
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        let title = |cx: &mut gpui::VisualTestContext| {
            cx.debug_bounds("library-collection")
                .unwrap_or_else(|| unreachable!())
        };
        wall.update(cx, |w, cx| w.toggle_filters(cx));
        draw(&wall, &fake, 1, cx);
        let compact = title(cx);
        let count = cx.debug_bounds("library-count");
        let panel = cx.debug_bounds("filter-done");
        let rest_y = wall.read_with(cx, |w, _| {
            w.art_bounds(0).unwrap_or_else(|| unreachable!()).origin.y
        });

        let now = Instant::now();
        wall.update(cx, |w, cx| {
            // Start downward so the touchpad gesture latches, then pull back past the top.
            w.scroll_by(
                Wheel {
                    dy: 20.,
                    unaccelerated_dy: 20.,
                    phase: ScrollPhase::Began,
                    momentum: ScrollPhase::None,
                    precise: true,
                    time: 1.,
                },
                TouchPhase::Started,
                w.viewport,
                now,
            );
            w.scroll_by(
                Wheel {
                    dy: -20.,
                    unaccelerated_dy: -20.,
                    phase: ScrollPhase::Changed,
                    momentum: ScrollPhase::None,
                    precise: true,
                    time: 1.02,
                },
                TouchPhase::Moved,
                w.viewport,
                now + Duration::from_millis(20),
            );
            w.scroll_by(
                Wheel {
                    dy: -200.,
                    unaccelerated_dy: -200.,
                    phase: ScrollPhase::Changed,
                    momentum: ScrollPhase::None,
                    precise: true,
                    time: 1.04,
                },
                TouchPhase::Moved,
                w.viewport,
                now + Duration::from_millis(40),
            );
            cx.notify();
        });
        draw(&wall, &fake, 1, cx);
        assert!(wall.read_with(cx, |w, _| w.elastic.shown() < 0.));
        let stretched_y = wall.read_with(cx, |w, _| {
            w.art_bounds(0).unwrap_or_else(|| unreachable!()).origin.y
        });
        assert!(stretched_y > rest_y);
        assert_eq!(title(cx), compact);
        assert_eq!(cx.debug_bounds("library-count"), count);
        assert_eq!(cx.debug_bounds("filter-done"), panel);
    }

    #[gpui::test]
    fn header_keeps_focus_and_blocks_the_tiles_beneath_it(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        let opened = Rc::new(Cell::new(false));
        let flag = opened.clone();
        let _sub =
            cx.update(|_, cx| cx.subscribe(&wall, move |_, _: &OpenAlbum, _| flag.set(true)));
        let title = |cx: &mut gpui::VisualTestContext| {
            cx.debug_bounds("library-collection")
                .unwrap_or_else(|| unreachable!("title"))
        };
        let start = title(cx);
        let scroll_header = |cx: &mut gpui::VisualTestContext| {
            let position = title(cx).center();
            let before = wall.read_with(cx, |w, _| w.top);
            cx.update(|window, cx| {
                let scroll = ScrollEvent {
                    position,
                    delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-12.))),
                    ..Default::default()
                };
                window.dispatch_event(gpui::PlatformInput::Scroll(scroll), cx);
            });
            assert!(
                wall.read_with(cx, |w, _| w.top > before),
                "scroll over title"
            );
        };
        scroll_header(cx);
        assert!(cx.debug_bounds("library-order").is_some());
        assert!(cx.debug_bounds("library-filters").is_none());
        let focus = cx.update(|window, cx| {
            window.focus_next(cx);
            window.focused(cx)
        });
        assert!(focus.is_some());
        for top in [COLLAPSE / 2., HEADER + 25.] {
            wall.update(cx, |w, cx| {
                w.top = top;
                cx.notify();
            });
            draw(&wall, &fake, 1, cx);
            assert_eq!(cx.update(|window, cx| window.focused(cx)), focus);
        }
        assert!(title(cx).size.width < start.size.width);
        scroll_header(cx);
        let x = wall.read_with(cx, |w, _| w.art_bounds(1).unwrap_or_default().center().x);
        let covered = point(x, px(STRIP / 2.));
        cx.simulate_click(covered, gpui::Modifiers::none());
        cx.simulate_mouse_down(covered, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(covered, MouseButton::Right, gpui::Modifiers::none());
        assert!(!opened.get());
        assert!(wall.read_with(cx, |w, _| w.menu_open.is_none()));
        cx.simulate_click(point(x, px(STRIP + 10.)), gpui::Modifiers::none());
        assert!(opened.get(), "the part below the header is clickable");
    }

    #[gpui::test]
    fn lettered_jump_anchors_the_first_visible_line(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        cx.simulate_window_resize(cx.window_handle(), size(px(1100.), px(740.)));
        draw(&wall, &fake, 1, cx);
        let first = wall.update(cx, |w, _| {
            let first = w
                .layout
                .as_ref()
                .unwrap_or_else(|| unreachable!("layout"))
                .columns;
            w.jump(first);
            let anchor = w.anchor().unwrap_or_else(|| unreachable!("second line"));
            assert_eq!(anchor.index, first);
            assert_eq!(anchor.screen, STRIP + layout::GAP_Y);
            first
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(740.)));
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |w, _| {
            let art = w
                .art_bounds(first)
                .unwrap_or_else(|| unreachable!("visible tile"));
            assert_eq!(art.origin.y, px(TITLE_BAR + STRIP + layout::GAP_Y));
        });
    }

    #[gpui::test]
    fn opening_a_jump_never_moves_the_wall(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        for shape in [Shape::Lettered, Shape::Headed, Shape::Dated] {
            wall.update(cx, |w, cx| {
                if shape == Shape::Dated {
                    w.reset(WallKind::Albums, saved_order(WallKind::Albums, "year"), cx);
                    w.open(cx);
                }
                w.letters = shape == Shape::Lettered;
                cx.notify();
            });
            until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
            draw(&wall, &fake, 1, cx);
            wall.update(cx, |w, _| {
                assert_eq!(w.shape(), shape);
                let row = w.row(500).unwrap_or_else(|| unreachable!("loaded"));
                w.selected = Some(Selected {
                    id: row.id,
                    subject: row.subject,
                    index: 500,
                    epoch: w.epoch,
                    revision: w.revision,
                });
                w.jump(500);
                let top = w.top;
                let (_, _, art) = w.reach(600.).unwrap_or_else(|| unreachable!("selected"));
                assert!(f32::from(art.origin.y) >= TITLE_BAR + STRIP + layout::GAP_Y);
                assert_eq!(w.top, top, "{shape:?}");
            });
        }
    }

    #[gpui::test]
    fn index_veil_puts_the_index_away_and_nothing_under_it_answers(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        let opened = Rc::new(Cell::new(0));
        let count = Rc::clone(&opened);
        let _opened = cx.update(|_, cx| {
            cx.subscribe(&wall, move |_, _: &OpenAlbum, _| count.set(count.get() + 1))
        });
        let tile = wall.read_with(cx, |wall, _| wall.art_bounds(0));
        assert!(tile.is_some(), "the first tile is not laid out");
        let tile = tile.unwrap_or_default().center();
        // Without the index, a click on the tile opens it.
        cx.simulate_click(tile, gpui::Modifiers::none());
        assert_eq!(opened.get(), 1);
        let open_index = |cx: &mut gpui::VisualTestContext| {
            wall.update_in(cx, |wall, window, cx| {
                wall.open_index(
                    ritornel_ui::OverlayAnchor::Point(point(px(600.), px(400.))),
                    window,
                    cx,
                );
            });
            draw(&wall, &fake, 1, cx);
        };
        open_index(cx);
        cx.simulate_click(tile, gpui::Modifiers::none());
        open_index(cx);
        cx.simulate_mouse_down(tile, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(tile, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        wall.read_with(cx, |wall, _| {
            assert!(wall.index_anchor.is_none(), "the index is put away");
            assert!(
                wall.menu_open.is_none(),
                "no menu opened under the backdrop"
            );
        });
        assert_eq!(opened.get(), 1, "no tile opened under the backdrop");

        // Inside the panel (border 1, padding 10, 26-point letters 2 apart),
        // with rows under A and I and none under B.
        wall.update(cx, |wall, _| {
            wall.sections = vec![("A".into(), 0), ("I".into(), 500)];
            wall.layout = None;
        });
        open_index(cx);
        let letter = |at: usize| point(px(611. + 28. * at as f32 + 13.), px(424.));
        let padding = point(px(604.), px(404.));
        for at in [padding, letter(1)] {
            cx.simulate_click(at, gpui::Modifiers::none());
        }
        for at in [padding, letter(0)] {
            cx.simulate_mouse_down(at, MouseButton::Right, gpui::Modifiers::none());
            cx.simulate_mouse_up(at, MouseButton::Right, gpui::Modifiers::none());
        }
        cx.run_until_parked();
        wall.read_with(cx, |wall, _| {
            assert!(
                wall.index_anchor.is_some(),
                "a press in the panel keeps it open"
            );
            assert!(wall.menu_open.is_none());
            assert_eq!(wall.top, 0.);
        });
        cx.simulate_click(letter(8), gpui::Modifiers::none());
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |wall, _| {
            assert!(wall.index_anchor.is_none(), "I puts the index away");
            assert!(wall.top > 0., "and jumps to its rows");
        });
    }

    #[gpui::test]
    fn letter_index_fits_inside_minimum_window_without_clipping(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        cx.simulate_window_resize(cx.window_handle(), gpui::size(px(860.), px(560.)));
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);

        // Anchor to a letter near the bottom-left edge of an 860×560 window:
        // opening below would clip past y=560, so OverlayHost flips it above.
        let letter_bounds = Bounds::new(point(px(24.), px(500.)), gpui::size(px(40.), px(48.)));
        wall.update_in(cx, |wall, window, cx| {
            wall.open_index(
                ritornel_ui::OverlayAnchor::Bounds {
                    bounds: letter_bounds,
                    placement: ritornel_ui::AnchorPlacement::BelowStart,
                    gap: 6.,
                },
                window,
                cx,
            );
        });
        draw(&wall, &fake, 1, cx);
        let panel = cx
            .debug_bounds("index-panel")
            .unwrap_or_else(|| unreachable!("index-panel should be drawn"));
        assert!(panel.left() >= px(0.), "panel left clipped: {panel:?}");
        assert!(panel.right() <= px(860.), "panel right clipped: {panel:?}");
        assert!(panel.top() >= px(0.), "panel top clipped: {panel:?}");
        assert!(
            panel.bottom() <= px(560.),
            "panel bottom clipped: {panel:?}"
        );
        assert!(
            panel.bottom() <= letter_bounds.top(),
            "panel should flip above a bottom-edge letter: {panel:?}"
        );
    }

    /// Row 200 at the top of a drawn wall, 10 points of it out of sight,
    /// then two refreshes while another page is shown: the first finds row
    /// 200 at 210, the second at `second`, once `unsettled`, a flag of the
    /// fake's set through its first try, is cleared. The top before them,
    /// after the next draw, and where row 230 is then.
    fn refreshed_twice_hidden(
        second: Option<u64>,
        unsettled: Option<fn(&Fake) -> &std::sync::atomic::AtomicBool>,
        cx: &mut gpui::TestAppContext,
    ) -> [f32; 3] {
        /// The wall, or another page in its place.
        struct Host(gpui::Entity<Wall>, bool);
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().children(self.1.then(|| self.0.clone()))
            }
        }
        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        let (host, cx) = cx.add_window_view(|_, cx| {
            let player = cx.new(|cx| crate::player::Player::unheard(&link, cx));
            Host(cx.new(|cx| Wall::new(link, player, cx)), true)
        });
        let wall = host.read_with(cx, |host, _| host.0.clone());
        let net = Net::satellite(fake.client(), true);
        wall.update(cx, |wall, cx| wall.start(Arc::new(net), cx));
        // Five columns put row 200 at the start of a line.
        cx.simulate_resize(size(px(1100.), px(900.)));
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |wall, _| {
            if let Some(layout) = &wall.layout {
                wall.top = HEADER + layout.y_of(200) + 10.;
            }
        });
        draw(&wall, &fake, 1, cx);
        let before = wall.read_with(cx, |wall, _| wall.top);
        let mut id = [0; 16];
        id[..8].copy_from_slice(&200u64.to_be_bytes());
        let anchor = ritornel_contract::ArtistId::from(Id::from_bytes(id)).to_string();
        let visit = wall.update(cx, |w, cx| w.leave(cx));
        host.update(cx, |host, cx| {
            host.1 = false;
            cx.notify();
        });
        for (revision, at) in [(2, Some(210)), (3, second)] {
            fake.catalog_revision.store(revision, Ordering::SeqCst);
            fake.locate_for
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(anchor.clone(), at);
            if revision == 3
                && let Some(flag) = unsettled
            {
                // Not settled where it is: the anchor is kept, and looked for again.
                flag(&fake).store(true, Ordering::SeqCst);
                wall.update(cx, |wall, cx| wall.replace(PAGE_RETRIES, cx));
                until(&wall, &fake, cx, |wall| {
                    wall.revision == revision || wall.replace_failed
                });
                wall.read_with(cx, |wall, _| {
                    assert_eq!(wall.pending_anchor.map(|anchor| anchor.index), Some(210));
                });
                flag(&fake).store(false, Ordering::SeqCst);
                cx.executor().advance_clock(RETRY_MOST);
                until(&wall, &fake, cx, |wall| {
                    wall.revision == revision && wall.replacing.is_none() && !wall.replace_failed
                });
            } else {
                wall.update(cx, |wall, cx| wall.replace(PAGE_RETRIES, cx));
                until(&wall, &fake, cx, |wall| wall.revision == revision);
            }
            wall.read_with(cx, |wall, _| {
                assert!(wall.layout.is_none());
                assert_eq!(
                    wall.pending_anchor.map(|anchor| anchor.index),
                    at.map(|at| at as usize)
                );
            });
        }
        wall.update(cx, |w, cx| {
            let reads = w.opening;
            w.restore(&visit, cx);
            assert!(w.open, "the hidden wall has already refreshed");
            assert_eq!(w.opening, reads, "Back must reuse the refreshed list");
        });
        host.update(cx, |host, cx| {
            host.1 = true;
            cx.notify();
        });
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |wall, _| {
            assert!(wall.layout.is_some(), "the wall was not laid out");
            let row = wall.layout.as_ref().map_or(0., |layout| layout.y_of(230));
            [before, wall.top, row]
        })
    }

    #[gpui::test]
    fn hidden_refreshes_find_their_anchor_again_by_subject(cx: &mut gpui::TestAppContext) {
        let [_, top, row] = refreshed_twice_hidden(Some(230), None, cx);
        let expected = HEADER + row + 10.;
        assert!((top - expected).abs() < 0.5, "top {top} not {expected}");
    }

    #[gpui::test]
    fn hidden_refresh_keeps_an_anchor_found_in_another_revision(cx: &mut gpui::TestAppContext) {
        let [_, top, row] = refreshed_twice_hidden(Some(230), Some(|fake| &fake.drift_locate), cx);
        let expected = HEADER + row + 10.;
        assert!((top - expected).abs() < 0.5, "top {top} not {expected}");
    }

    #[gpui::test]
    fn hidden_refresh_keeps_an_anchor_through_a_failed_locate(cx: &mut gpui::TestAppContext) {
        let [_, top, row] = refreshed_twice_hidden(Some(230), Some(|fake| &fake.fail_locate), cx);
        let expected = HEADER + row + 10.;
        assert!((top - expected).abs() < 0.5, "top {top} not {expected}");
    }

    #[gpui::test]
    fn refresh_with_the_header_in_view_stays_put(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        // Rows added above the first push it a line down, or more.
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(20);
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        // Once the first row crosses the compact strip, it becomes the
        // anchor. Until then keep the amount of header showing unchanged.
        let boundary = HEADER - STRIP;
        for (revision, top) in [(2, 0.), (3, COLLAPSE / 2.), (4, boundary)] {
            wall.update(cx, |wall, _| wall.top = top);
            draw(&wall, &fake, 1, cx);
            fake.catalog_revision.store(revision, Ordering::SeqCst);
            wall.update(cx, |wall, cx| wall.replace(PAGE_RETRIES, cx));
            until(&wall, &fake, cx, |wall| {
                wall.revision == revision && wall.replacing.is_none()
            });
            draw(&wall, &fake, 1, cx);
            assert_eq!(wall.read_with(cx, |wall, _| wall.top), top);
        }
        let top = boundary + 1.;
        wall.update(cx, |w, _| w.top = top);
        fake.catalog_revision.store(5, Ordering::SeqCst);
        wall.update(cx, |w, cx| w.replace(PAGE_RETRIES, cx));
        until(&wall, &fake, cx, |w| w.revision == 5);
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |w, _| {
            let layout = w.layout.as_ref().unwrap_or_else(|| unreachable!("drawn"));
            assert_eq!(w.top, top + layout.y_of(20));
        });
    }

    #[gpui::test]
    fn drawn_refresh_holds_an_unsettled_anchor_until_found(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        // Five columns put row 200 at the start of a line.
        cx.simulate_resize(size(px(1100.), px(900.)));
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        wall.update(cx, |wall, _| {
            if let Some(layout) = &wall.layout {
                wall.top = HEADER + layout.y_of(200) + 10.;
            }
        });
        draw(&wall, &fake, 1, cx);
        let before = wall.read_with(cx, |wall, _| wall.top);
        let mut id = [0; 16];
        id[..8].copy_from_slice(&200u64.to_be_bytes());
        let anchor = ritornel_contract::ArtistId::from(Id::from_bytes(id)).to_string();
        fake.locate_for
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(anchor, Some(230));

        // Found only in another revision on every try: drawn meanwhile, the
        // wall stays where it is and the anchor waits for the next refresh.
        fake.drift_locate.store(true, Ordering::SeqCst);
        fake.catalog_revision.store(2, Ordering::SeqCst);
        wall.update(cx, |wall, cx| wall.replace(PAGE_RETRIES, cx));
        until(&wall, &fake, cx, |wall| wall.revision == 2);
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |wall, _| {
            assert!(wall.layout.is_some());
            assert!(wall.pending_anchor.is_some(), "the anchor was let go");
            assert_eq!(wall.top, before);
        });

        fake.drift_locate.store(false, Ordering::SeqCst);
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |wall| wall.replacing.is_none());
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |wall, _| {
            assert!(wall.pending_anchor.is_none());
            let row = wall.layout.as_ref().map_or(0., |layout| layout.y_of(230));
            let expected = HEADER + row + 10.;
            assert!(
                (wall.top - expected).abs() < 0.5,
                "top {} not {expected}",
                wall.top
            );
        });
    }

    #[gpui::test]
    fn moves_during_a_refresh_beat_its_anchor(cx: &mut gpui::TestAppContext) {
        type Move = fn(&mut Wall, &mut Window, &mut Context<Wall>);
        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        // Five columns put row 200 at the start of a line.
        cx.simulate_resize(size(px(1100.), px(900.)));
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        let moves: [(&str, Move); 3] = [
            ("scroll", |wall, _, _| {
                let wheel = crate::elastic::Wheel::plain(300.);
                wall.scroll_by(wheel, TouchPhase::Moved, 600., Instant::now());
            }),
            ("jump", |wall, _, _| wall.jump(400)),
            ("arrow", |wall, window, cx| {
                wall.step(layout::Step::Up, window, cx);
            }),
        ];
        for (revision, (name, moving)) in (2..).zip(moves) {
            wall.update(cx, |wall, _| {
                wall.selected = None;
                if let Some(layout) = &wall.layout {
                    wall.top = HEADER + layout.y_of(200) + 10.;
                }
            });
            draw(&wall, &fake, 1, cx);
            // The arrows' first press chooses a tile; the next moves from it.
            wall.update_in(cx, |wall, window, cx| {
                wall.step(layout::Step::Down, window, cx);
            });
            draw(&wall, &fake, 1, cx);
            let anchor = wall.update(cx, |wall, _| match wall.anchor()?.subject {
                Subject::Artist(id) => Some(ritornel_contract::ArtistId::from(id).to_string()),
                Subject::Album(_) | Subject::Song(_) => None,
            });
            let Some(anchor) = anchor else {
                unreachable!("the row at the top is read");
            };
            // Move row 200 to 600. A second refresh after an arrow move
            // must see the same ordering in list and locate, including the
            // new occupant of the row just below the header.
            let shift = (revision - 1) * 400 % ROWS;
            fake.artist_shift.store(shift, Ordering::SeqCst);
            let positions: HashMap<_, _> = artists(0, ROWS, &[], shift)
                .into_iter()
                .enumerate()
                .map(|(i, row)| (row.artist_id.to_string(), Some(i as u64)))
                .collect();
            assert_eq!(positions.get(&anchor), Some(&Some(600)));
            *fake
                .locate_for
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = positions;
            let (release, held) = tokio::sync::oneshot::channel();
            *fake
                .hold_locate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((anchor, held));
            fake.catalog_revision.store(revision, Ordering::SeqCst);
            let before = wall.read_with(cx, |wall, _| wall.top);
            let moved = wall.update_in(cx, |wall, window, cx| {
                wall.replace(PAGE_RETRIES, cx);
                moving(wall, window, cx);
                wall.top
            });
            assert_ne!(moved, before, "{name} did not move the wall");
            let _ = release.send(());
            until(&wall, &fake, cx, |wall| wall.revision == revision);
            // A selection moved meanwhile is found again by one more refresh.
            cx.executor().advance_clock(Duration::from_secs(2));
            until(&wall, &fake, cx, |wall| wall.replacing.is_none());
            draw(&wall, &fake, 1, cx);
            assert_eq!(wall.read_with(cx, |wall, _| wall.top), moved, "{name}");
        }
    }

    #[gpui::test]
    fn hidden_refresh_drops_an_anchor_since_gone(cx: &mut gpui::TestAppContext) {
        // Row 200 is gone by the second: the wall stays where it was.
        let [before, top, _] = refreshed_twice_hidden(None, None, cx);
        assert!(before > 0.);
        assert_eq!(top, before);
    }

    #[gpui::test]
    fn reveal_clears_on_failed_locate_and_survives_refresh_before_draw(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, _link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);

        let mut id = [0; 16];
        id[..8].copy_from_slice(&500u64.to_be_bytes());
        let artist = Id::from_bytes(id);
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(500);
        wall.update(cx, |wall, cx| wall.reveal(artist, cx));
        until(&wall, &fake, cx, |wall| {
            wall.reveal_at == Some(500) || wall.top > 0.
        });
        draw(&wall, &fake, 1, cx);
        assert!(wall.read_with(cx, |w, _| w.reveal.is_none() && w.top > 0.));

        // Refresh before `render()` consumes `reveal_at`: `reveal` survives and re-locates.
        wall.update(cx, |wall, cx| {
            wall.top = 0.;
            wall.reveal = Some(artist);
            wall.reveal_at = Some(500);
            fake.catalog_revision.store(2, Ordering::SeqCst);
            wall.replace(PAGE_RETRIES, cx);
        });
        until(&wall, &fake, cx, |wall| {
            wall.revision == 2
                && wall.replacing.is_none()
                && (wall.reveal_at == Some(500) || wall.top > 0.)
        });
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |wall, _| {
            assert!(wall.reveal.is_none());
            assert!(wall.reveal_at.is_none());
            assert!(wall.top > 0.);
        });

        // A failed locate clears `wall.reveal` rather than retrying later.
        fake.fail_locate.store(true, Ordering::SeqCst);
        wall.update(cx, |wall, cx| wall.reveal(artist, cx));
        until(&wall, &fake, cx, |wall| wall.reveal.is_none());
        wall.read_with(cx, |wall, _| {
            assert!(wall.reveal.is_none());
            assert!(wall.reveal_at.is_none());
        });
    }

    #[gpui::test]
    fn replace_preserves_selection_across_repeated_locate_drift(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        fake.catalog_revision.store(1, Ordering::SeqCst);
        let (wall, _link, cx) = wall_with_link(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);

        fake.catalog_revision.store(2, Ordering::SeqCst);
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(500);
        wall.update(cx, |wall, _| wall.replacing = Some(gpui::Task::ready(())));
        wall.update_in(cx, |wall, window, cx| {
            wall.typed = "Invented Artist 0500".into();
            wall.ask(window, cx);
        });
        until(&wall, &fake, cx, |wall| wall.pending_jump);

        // 3x drift clears `wall.layout` and schedules retry without a draw in between.
        fake.catalog_revision.store(1, Ordering::SeqCst);
        fake.drift_locate.store(true, Ordering::SeqCst);
        wall.update(cx, |wall, cx| {
            wall.replacing = None;
            wall.replace_again = false;
            wall.replace(PAGE_RETRIES, cx);
        });
        until(&wall, &fake, cx, |wall| {
            wall.epoch >= 2 && wall.replacing.is_some()
        });
        wall.read_with(cx, |wall, _| {
            assert!(wall.pending_jump);
            assert_eq!(
                wall.selected.as_ref().map(|s| (s.index, s.revision)),
                Some((500, 2))
            );
        });

        // Hidden-wall retry (`wall.layout.is_none()`) preserves selection & pending_jump.
        wall.update(cx, |wall, _| wall.layout = None);
        fake.drift_locate.store(false, Ordering::SeqCst);
        fake.catalog_revision.store(2, Ordering::SeqCst);
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |wall| {
            wall.revision == 2 && wall.replacing.is_none()
        });
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |wall, _| {
            assert!(!wall.pending_jump);
            assert!(wall.top > 0.);
            assert_eq!(
                wall.selected.as_ref().map(|s| (s.index, s.revision)),
                Some((500, 2))
            );
        });

        // Transient locate failure preserves selection and recovers on retry.
        fake.fail_locate.store(true, Ordering::SeqCst);
        fake.catalog_revision.store(3, Ordering::SeqCst);
        wall.update(cx, |wall, cx| wall.replace(PAGE_RETRIES, cx));
        until(&wall, &fake, cx, |wall| {
            wall.replace_failed && wall.replacing.is_none()
        });
        wall.read_with(cx, |wall, _| {
            assert_eq!(
                wall.selected.as_ref().map(|s| (s.index, s.revision)),
                Some((500, 2))
            );
        });
        fake.fail_locate.store(false, Ordering::SeqCst);
        cx.executor().advance_clock(RETRY_FIRST);
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |wall| {
            wall.revision == 3 && wall.replacing.is_none()
        });
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |wall, _| {
            assert!(!wall.pending_jump);
            assert!(wall.top > 0.);
            assert_eq!(
                wall.selected.as_ref().map(|s| (s.index, s.revision)),
                Some((500, 3))
            );
        });

        fake.catalog_revision.store(4, Ordering::SeqCst);
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        wall.update(cx, |wall, cx| wall.replace(PAGE_RETRIES, cx));
        until(&wall, &fake, cx, |wall| {
            wall.revision == 4 && wall.replacing.is_none()
        });
        wall.read_with(cx, |wall, _| assert!(wall.selected.is_none()));
    }

    #[test]
    fn letter_ink_holds_without_spinning_and_skips_fade_on_headed_and_dated() {
        let start = Instant::now();
        let mut motion = Motion::default();
        assert!(matches!(
            letter_ink(&motion, start, Shape::Lettered),
            Hold::Idle
        ));

        motion.moved_at = Some(start);
        for shape in [Shape::Lettered, Shape::Headed, Shape::Dated] {
            assert!(matches!(
                letter_ink(&motion, start + Duration::from_millis(200), shape),
                Hold::Holding(rem) if rem == Duration::from_millis(250)
            ));
        }

        // At 600 ms (past the 450 ms scrollbar hold): only Lettered fades;
        // Headed and Dated go straight to Idle with zero letter-fade frames.
        let mid = start + Duration::from_millis(600);
        assert!(matches!(
            letter_ink(&motion, mid, Shape::Lettered),
            Hold::Fading(level) if level > 0. && level < 1.
        ));
        assert!(matches!(
            letter_ink(&motion, mid, Shape::Headed),
            Hold::Idle
        ));
        assert!(matches!(letter_ink(&motion, mid, Shape::Dated), Hold::Idle));

        let done = start + Duration::from_millis(1200);
        assert!(matches!(
            letter_ink(&motion, done, Shape::Lettered),
            Hold::Idle
        ));
    }

    #[gpui::test]
    fn wall_static_holds_arm_one_shot_wakes_and_clear_on_expiry(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);

        // Scroll sets moved_at and arms one-shot scroll_wake during the 450 ms hold.
        wall.update(cx, |wall, cx| {
            wall.motion.moved_at = Some(Instant::now());
            cx.notify();
        });
        draw(&wall, &fake, 1, cx);
        assert!(wall.read_with(cx, |w, _| w.scroll_wake.is_some()));

        // Firing scroll_wake past SCROLL_HOLD clears the wake and ends moving().
        wall.update(cx, |wall, _| {
            wall.motion.moved_at = Some(Instant::now() - SCROLL_HOLD - Duration::from_millis(10));
        });
        cx.executor()
            .advance_clock(SCROLL_HOLD + Duration::from_millis(2));
        cx.run_until_parked();
        assert!(wall.read_with(cx, |w, _| w.scroll_wake.is_none()));
        draw(&wall, &fake, 1, cx);
        assert!(wall.read_with(cx, |w, _| {
            !w.motion.moving(Instant::now(), SCROLL_HOLD) && w.scroll_wake.is_none()
        }));

        // An active highlight ring arms one-shot here_wake during its 1.21 s hold.
        // Set `here` directly so the test does not depend on the host OS's
        // Reduce Motion setting (e.g. headless Windows CI runners).
        let id = Id::from_bytes([1; 16]);
        wall.update(cx, |wall, cx| {
            wall.here = Some((id, Instant::now()));
            wall.here_wake = None;
            cx.notify();
        });
        draw(&wall, &fake, 1, cx);
        assert!(wall.read_with(cx, |w, _| w.here.is_some() && w.here_wake.is_some()));

        // Past HERE_TOTAL, rendering clears both here and here_wake cleanly.
        wall.update(cx, |wall, cx| {
            wall.here = Some((id, Instant::now() - HERE_TOTAL - Duration::from_millis(10)));
            cx.notify();
        });
        draw(&wall, &fake, 1, cx);
        assert!(wall.read_with(cx, |w, _| w.here.is_none() && w.here_wake.is_none()));
    }

    fn cover_ids() -> Vec<Id> {
        (0..ROWS)
            .map(|i| {
                let mut bytes = [0u8; 16];
                bytes[..8].copy_from_slice(&(i + 1).to_be_bytes());
                bytes[15] = 0xAA;
                Id::from_bytes(bytes)
            })
            .collect()
    }

    fn seeded_cover_wall(
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<Wall>, Fake, &mut gpui::VisualTestContext) {
        let fake = Fake {
            images: cover_ids(),
            ..Default::default()
        };
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        cx.simulate_resize(size(px(1440.), px(900.)));
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        (wall, fake, cx)
    }

    /// Drives steady 120 Hz scroll events from `start_top` so `Motion::velocity`
    /// converges to `velocity`, returning the final event timestamp.
    fn scroll_steady(wall: &mut Wall, start_top: f32, velocity: f32, viewport: f32) -> Instant {
        let t0 = Instant::now();
        wall.top = start_top;
        wall.motion = Motion::default();
        let dt = Duration::from_micros(8_333);
        let step = velocity / 120.;
        for i in 0..8 {
            let phase = if i == 0 {
                TouchPhase::Started
            } else {
                TouchPhase::Moved
            };
            wall.scroll_by(
                crate::elastic::Wheel::plain(step),
                phase,
                viewport,
                t0 + dt * i,
            );
        }
        t0 + dt * 7
    }

    fn planned_ids(wall: &Wall) -> Vec<Id> {
        wall.wants
            .as_ref()
            .map(|sender| sender.borrow().ids.clone())
            .unwrap_or_default()
    }

    fn land_cover(wall: &mut Wall, art: Id, px_size: u32, frame: u64, cx: &mut Context<Wall>) {
        let image = Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]));
        wall.covers.land(
            covers::Arrived::Ready {
                art,
                px: px_size,
                image,
                color: gpui::Rgba::default(),
                bytes: (px_size as usize).pow(2) * 4,
            },
            px_size,
            |_| false,
            frame,
            cx,
        );
    }

    #[gpui::test]
    fn upward_scroll_plans_leading_covers_symmetrically_with_downward(
        cx: &mut gpui::TestAppContext,
    ) {
        let (wall, _fake, cx) = seeded_cover_wall(cx);
        let viewport = 772.;
        let scale = 2.;
        let px_size = (Style::Grid.max_side() * scale).ceil() as u32;
        assert_eq!(px_size, 464);

        let plan_with_velocity =
            |wall: &mut Wall, start_top: f32, velocity: f32, cx: &mut Context<Wall>| -> Vec<Id> {
                let now = scroll_steady(wall, start_top, velocity, viewport);
                wall.plan(viewport, px_size, scale, now, cx);
                planned_ids(wall)
            };

        wall.update(cx, |wall, cx| {
            let layout = wall
                .layout
                .clone()
                .unwrap_or_else(|| unreachable!("layout"));
            let header = HEADER + wall.panel_height();
            let mid = header + layout.height * 0.5;

            // 1. Small throws (|velocity| <= 600 or |throw| <= 0.5 * viewport):
            // the first offscreen line beyond the leading edge must be wanted in both directions.
            for speed in [500., 800.] {
                let down = plan_with_velocity(wall, mid, speed, cx);
                let down_top = wall.top;
                let down_vis_end = layout
                    .lines_between(down_top - header, down_top - header + viewport)
                    .last()
                    .map_or(0., |line| line.y + layout.pitch);
                let down_next = layout
                    .lines_between(down_vis_end + 1., down_vis_end + layout.pitch)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| unreachable!("down line"));
                for index in down_next.first..down_next.first + down_next.count {
                    let art = wall
                        .row(index)
                        .and_then(|r| r.art)
                        .unwrap_or_else(|| unreachable!());
                    assert!(
                        down.contains(&art),
                        "downward speed {speed} missed leading cover at index {index}"
                    );
                }

                let up = plan_with_velocity(wall, mid, -speed, cx);
                let up_top = wall.top;
                let up_vis_start = layout
                    .lines_between(up_top - header, up_top - header + viewport)
                    .first()
                    .map_or(0., |line| line.y);
                let up_prev = layout
                    .lines_between(up_vis_start - layout.pitch, up_vis_start - 1.)
                    .into_iter()
                    .last()
                    .unwrap_or_else(|| unreachable!("up line"));
                for index in up_prev.first..up_prev.first + up_prev.count {
                    let art = wall
                        .row(index)
                        .and_then(|r| r.art)
                        .unwrap_or_else(|| unreachable!());
                    assert!(
                        up.contains(&art),
                        "upward speed {speed} missed leading cover at index {index}"
                    );
                }
            }

            // 2. Fast flicks hitting the Retina working-set cap (capacity = 92 at 464 px):
            // covers immediately ahead of the viewport must not be cut off or placed behind
            // covers thousands of points farther away.
            let down_fast = plan_with_velocity(wall, mid, 12_000., cx);
            let down_top = wall.top;
            let down_near_line = layout
                .lines_between(
                    down_top - header + viewport + 1.,
                    down_top - header + viewport + layout.pitch,
                )
                .into_iter()
                .next()
                .unwrap_or_else(|| unreachable!("down near"));
            let down_far_line = layout
                .lines_between(
                    down_top - header + viewport + 2_000.,
                    down_top - header + viewport + 2_000. + layout.pitch,
                )
                .into_iter()
                .next()
                .unwrap_or_else(|| unreachable!("down far"));
            let down_near_art = wall
                .row(down_near_line.first)
                .and_then(|r| r.art)
                .unwrap_or_else(|| unreachable!());
            let down_far_art = wall
                .row(down_far_line.first)
                .and_then(|r| r.art)
                .unwrap_or_else(|| unreachable!());
            let down_near_pos = down_fast.iter().position(|id| *id == down_near_art);
            let down_far_pos = down_fast.iter().position(|id| *id == down_far_art);
            assert!(
                down_near_pos.is_some() && down_far_pos.is_some() && down_near_pos < down_far_pos,
                "downward fast flick should want near ({down_near_pos:?}) \
                 before far ({down_far_pos:?})"
            );

            let up_fast = plan_with_velocity(wall, mid, -12_000., cx);
            let up_top = wall.top;
            let up_near_line = layout
                .lines_between(up_top - header - layout.pitch, up_top - header - 1.)
                .into_iter()
                .last()
                .unwrap_or_else(|| unreachable!("up near"));
            let up_far_line = layout
                .lines_between(
                    up_top - header - 2_000. - layout.pitch,
                    up_top - header - 2_000.,
                )
                .into_iter()
                .last()
                .unwrap_or_else(|| unreachable!("up far"));
            let up_near_art = wall
                .row(up_near_line.first)
                .and_then(|r| r.art)
                .unwrap_or_else(|| unreachable!());
            let up_far_art = wall
                .row(up_far_line.first)
                .and_then(|r| r.art)
                .unwrap_or_else(|| unreachable!());
            let up_near_pos = up_fast.iter().position(|id| *id == up_near_art);
            let up_far_pos = up_fast.iter().position(|id| *id == up_far_art);
            assert!(
                up_near_pos.is_some() && up_far_pos.is_some() && up_near_pos < up_far_pos,
                "upward fast flick should want near ({up_near_pos:?}) \
                 before far ({up_far_pos:?})"
            );

            // 3. Approaching the top of the wall: row 0 must still be wanted when rest clamps to 0.
            let near_top = plan_with_velocity(wall, 450., -800., cx);
            let first_art = wall
                .row(0)
                .and_then(|r| r.art)
                .unwrap_or_else(|| unreachable!());
            assert!(
                near_top.contains(&first_art),
                "scrolling up into the top of the wall must want row 0"
            );
        });
    }

    #[gpui::test]
    fn upward_and_downward_flicks_prefetch_covers_symmetrically(cx: &mut gpui::TestAppContext) {
        let (wall, _fake, cx) = seeded_cover_wall(cx);
        let viewport = 772.;
        let scale = 2.;
        let px_size = (Style::Grid.max_side() * scale).ceil() as u32;

        let simulate = |wall: &mut Wall,
                        start_top: f32,
                        initial_speed: f32,
                        cx: &mut Context<Wall>|
         -> (usize, usize) {
            wall.covers.drain(None, cx);
            wall.top = start_top;
            wall.motion = Motion::default();
            wall.frame = 10;
            let layout = wall
                .layout
                .clone()
                .unwrap_or_else(|| unreachable!("layout"));
            let header = HEADER + wall.panel_height();
            let t0 = Instant::now();
            let dt = 1. / 60.;
            let tau = 0.45f32;
            let mut prev_visible: HashSet<usize> = HashSet::new();
            let mut entered_total = 0usize;
            let mut entered_blank = 0usize;

            for step in 0..160 {
                let now = t0 + Duration::from_secs_f32(step as f32 * dt);
                let v = initial_speed * (-(step as f32 * dt) / tau).exp();
                let phase = if step == 0 {
                    TouchPhase::Started
                } else if step == 3 {
                    TouchPhase::Ended
                } else {
                    TouchPhase::Moved
                };
                if v.abs() > 40. {
                    wall.scroll_by(crate::elastic::Wheel::plain(v * dt), phase, viewport, now);
                }
                wall.frame += 1;
                wall.plan(viewport, px_size, scale, now, cx);

                // Count newly visible tiles across the whole flick.
                let wall_top = wall.top - header;
                let visible_lines = layout.lines_between(wall_top, wall_top + viewport);
                let mut now_visible = HashSet::new();
                for line in &visible_lines {
                    for index in line.first..line.first + line.count {
                        now_visible.insert(index);
                        if step > 5 && !prev_visible.contains(&index) {
                            entered_total += 1;
                            if let Some(art) = wall.row(index).and_then(|r| r.art)
                                && wall.covers.get(art, px_size, wall.frame).is_none()
                            {
                                entered_blank += 1;
                            }
                        }
                    }
                }
                prev_visible = now_visible;

                // Land 4 covers per frame from the front of `wants.ids`, matching
                // bounded fetch + decode throughput on a Retina grid.
                let frame = wall.frame;
                for art in planned_ids(wall).into_iter().take(4) {
                    land_cover(wall, art, px_size, frame, cx);
                }
            }
            (entered_total, entered_blank)
        };

        let results = wall.update(cx, |wall, cx| {
            let layout = wall
                .layout
                .clone()
                .unwrap_or_else(|| unreachable!("layout"));
            let header = HEADER + wall.panel_height();
            let low = header + 2_000.;
            let high = header + layout.height - 2_000. - viewport;
            let mut out = Vec::new();
            for speed in [800., 3_000., 6_000., 12_000.] {
                let down = simulate(wall, low, speed, cx);
                let up = simulate(wall, high, -speed, cx);
                out.push((speed, down, up));
            }
            out
        });
        for (speed, (down_total, down_blank), (up_total, up_blank)) in results {
            assert!(down_total > 0 && up_total > 0);
            assert!(
                down_blank < down_total / 2,
                "speed {speed}: baseline downward flick lost prefetch ({down_blank}/{down_total})"
            );
            assert!(
                up_blank <= down_blank + 2,
                "speed {speed}: upward flick entered more tiles without covers \
                 ({up_blank}/{up_total}) than downward ({down_blank}/{down_total})"
            );
        }
    }

    #[gpui::test]
    fn upward_flick_protects_imminent_cached_covers_from_eviction(cx: &mut gpui::TestAppContext) {
        let (wall, _fake, cx) = seeded_cover_wall(cx);
        let viewport = 772.;
        let scale = 2.;
        let px_size = (Style::Grid.max_side() * scale).ceil() as u32;

        wall.update(cx, |wall, cx| {
            let layout = wall
                .layout
                .clone()
                .unwrap_or_else(|| unreachable!("layout"));
            let header = HEADER + wall.panel_height();
            let mid = header + layout.height * 0.5;
            let now = scroll_steady(wall, mid, -12_000., viewport);
            let near_line = layout
                .lines_between(wall.top - header - layout.pitch, wall.top - header - 1.)
                .into_iter()
                .last()
                .unwrap_or_else(|| unreachable!("line above viewport"));
            let imminent: Vec<Id> = (near_line.first..near_line.first + near_line.count)
                .filter_map(|index| wall.row(index).and_then(|r| r.art))
                .collect();
            assert!(!imminent.is_empty());

            // Seed the cache near its 96 MiB budget with imminent covers older than unrelated ones.
            wall.covers.drain(None, cx);
            for &art in &imminent {
                land_cover(wall, art, px_size, 1, cx);
            }
            let capacity = wall.covers_capacity(px_size);
            let mut seeded = imminent.len();
            for index in (0..ROWS as usize).rev() {
                if seeded >= capacity {
                    break;
                }
                let Some(art) = wall.row(index).and_then(|r| r.art) else {
                    continue;
                };
                if imminent.contains(&art) {
                    continue;
                }
                land_cover(wall, art, px_size, 2, cx);
                seeded += 1;
            }

            // Planning the upward flick must touch the imminent covers so subsequent arrivals
            // evict unrelated entries instead.
            wall.frame = 20;
            wall.plan(viewport, px_size, scale, now, cx);
            for art in planned_ids(wall).into_iter().take(16) {
                land_cover(wall, art, px_size, 20, cx);
            }
            assert!(wall.covers.evicted > 0, "expected LRU eviction to trigger");
            for art in imminent {
                assert!(
                    wall.covers.touch(art, px_size, 20),
                    "imminent cover above viewport was evicted during upward flick"
                );
            }
        });
    }

    /// Each cover asked for at rest comes once and is kept, whatever the
    /// window, the layout and the place, however the covers are spread over
    /// frames. One let go would be asked for again, and draw the window again,
    /// for as long as the wall rests.
    #[gpui::test]
    fn resting_wall_asks_for_each_cover_once(cx: &mut gpui::TestAppContext) {
        let (wall, fake, cx) = seeded_cover_wall(cx);
        for (width, height) in [(860., 560.), (1000., 980.), (1400., 900.), (2560., 1400.)] {
            cx.simulate_resize(size(px(width), px(height)));
            for style in WallKind::Artists.styles() {
                let px_size = (style.max_side() * 2.).ceil() as u32;
                for place in [0.13, 0.61, 1.] {
                    let at = format!("{width}x{height}, {style:?}, {place} of the way down");
                    wall.update(cx, |wall, cx| {
                        wall.style = *style;
                        wall.top = place * wall.content_height();
                        wall.motion = Motion::default();
                        wall.covers.drain(None, cx);
                        cx.notify();
                    });
                    draw(&wall, &fake, 1, cx);
                    let mut coming = wall.read_with(cx, |wall, _| planned_ids(wall));
                    assert!(!coming.is_empty(), "{at}: nothing asked for");
                    // Out of order, over more frames than an unused cover outlives.
                    coming.sort_by_key(|art| art.as_bytes()[7].wrapping_mul(97));
                    for batch in coming.chunks(coming.len().div_ceil(4)) {
                        wall.update(cx, |wall, cx| {
                            for art in batch {
                                land_cover(wall, *art, px_size, wall.frame, cx);
                            }
                            cx.notify();
                        });
                        draw(&wall, &fake, 1, cx);
                    }
                    draw(&wall, &fake, 3, cx);
                    wall.read_with(cx, |wall, _| {
                        assert_eq!(planned_ids(wall), [], "{at}: asked for again");
                        assert_eq!(wall.covers.len(), coming.len(), "{at}: held");
                    });
                }
            }
        }
    }

    #[gpui::test]
    fn filter_sort_and_collection_edits_keep_listed_true(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        assert!(wall.read_with(cx, |w, _| w.listed()));

        // Editing a filter, sort order, or collection drops `open` during the
        // reload, but `listed()` stays true so the waiting screen never flashes.
        wall.update(cx, |w, cx| w.collection(WallKind::Albums, cx));
        assert!(wall.read_with(cx, |w, _| !w.open && w.listed()));

        wall.update(cx, |w, cx| {
            w.open = true;
            w.edit(&Choice::Order(BY_TITLE.clone()), cx);
        });
        assert!(wall.read_with(cx, |w, _| !w.open && w.listed()));

        wall.update(cx, |w, cx| {
            w.open = true;
            w.edit(
                &Choice::Filter(Some(filters::Rule::Released(1990, 1999))),
                cx,
            );
        });
        assert!(wall.read_with(cx, |w, _| !w.open && w.listed()));

        // Only a session end resets `listed()`.
        wall.update(cx, |w, cx| w.end(cx));
        assert!(wall.read_with(cx, |w, _| !w.listed()));
    }

    #[gpui::test]
    fn confirmed_empty_requires_explicit_zero_song_count(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);

        wall.update(cx, |w, _| {
            w.kind = WallKind::Artists;
            w.open = true;
            w.failed = false;
            w.total = 0;
            w.rules = Rules::default();
            w.totals.clear();
            w.songs_checked = false;
        });
        assert!(
            wall.read_with(cx, |w, _| !w.confirmed_empty() && !w.handles_blank()),
            "unknown Songs total must neither claim confirmed empty nor flash Wall::blank"
        );

        // Loose songs present: not empty, and Wall::blank owns the live header.
        wall.update(cx, |w, _| {
            w.totals.insert(WallKind::Songs, 7);
            w.songs_checked = true;
        });
        assert!(wall.read_with(cx, |w, _| !w.confirmed_empty() && w.handles_blank()));

        // Songs check failed: never traps user on confirmed_empty or claims the
        // whole library is empty.
        wall.update(cx, |w, _| {
            w.totals.clear();
            w.songs_checked = true;
        });
        assert!(wall.read_with(cx, |w, _| !w.confirmed_empty() && w.handles_blank()));
        assert_eq!(
            wall.update(cx, |w, cx| w.blank(cx).map(|b| b.title)),
            Some("No artists yet.".into()),
            "a failed Songs count must show collection-specific copy, not claim an empty library"
        );

        // Songs explicitly zero: confirmed empty.
        wall.update(cx, |w, _| {
            w.totals.insert(WallKind::Songs, 0);
        });
        assert!(wall.read_with(cx, |w, _| w.confirmed_empty() && !w.handles_blank()));
    }

    #[gpui::test]
    fn brief_reconnect_keeps_read_only_wall_scroll_and_gates_actions(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);

        wall.update(cx, |wall, cx| {
            wall.top = 300.;
            cx.notify();
        });
        draw(&wall, &fake, 1, cx);
        let kept_pages = wall.read_with(cx, |w, _| w.pages.len());
        assert!(kept_pages > 0);
        // Open the filter panel and select a visible tile before disconnecting
        // so filter, Esc, Enter, click, and right-click gating are all real.
        wall.update(cx, |w, cx| w.toggle_filters(cx));
        draw(&wall, &fake, 1, cx);
        assert!(wall.read_with(cx, |w, _| w.filters_open));
        let first_visible = wall.update(cx, |w, _| {
            let index = w.anchor().map_or(0, |a| a.index);
            let row = w.row(index).unwrap_or_else(|| unreachable!("visible row"));
            w.selected = Some(Selected {
                id: row.id,
                index,
                subject: row.subject,
                revision: w.revision,
                epoch: w.epoch,
            });
            index
        });
        draw(&wall, &fake, 1, cx);

        let opened = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let opened_count = std::rc::Rc::clone(&opened);
        let _open_sub = cx.update(|_, cx| {
            cx.subscribe(&wall, move |_, _: &OpenAlbum, _| {
                opened_count.set(opened_count.get() + 1);
            })
        });

        // Brief disconnect (`Why::Lost`): keep wall visible, scroll intact, stale = true.
        let link = wall.read_with(cx, |w, _| w.link.clone());
        link.update(cx, |link, cx| {
            link.state = State::Away {
                why: Why::Lost,
                message: None,
                data_dir: None,
            };
            cx.emit(LinkEvent::Away);
            cx.notify();
        });
        cx.run_until_parked();
        draw(&wall, &fake, 1, cx);

        wall.read_with(cx, |w, cx| {
            assert!(w.is_stale());
            assert!(w.open);
            assert!(w.filters_open);
            assert_eq!(w.pages.len(), kept_pages);
            assert_eq!(w.top, 300.);
            assert_eq!(w.reconnecting_name(link.read(cx)), Some("Studio Mac"));
        });
        // Actions are gated while stale: toggle/close filters, Enter, left-click, right-click.
        wall.update(cx, |w, cx| w.toggle_filters(cx));
        assert!(wall.read_with(cx, |w, _| w.filters_open));
        assert!(
            !wall.update(cx, |w, cx| w.close_filters(cx)),
            "Esc must not claim to close filters while stale"
        );
        assert!(wall.read_with(cx, |w, _| w.filters_open));
        cx.update(|window, cx| {
            wall.update(cx, |w, cx| w.open_selected(window, cx));
        });
        assert_eq!(opened.get(), 0, "Enter on selected tile must be gated");
        let bounds = wall
            .read_with(cx, |w, _| w.art_bounds(first_visible))
            .unwrap_or_else(|| unreachable!("visible tile bounds"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.simulate_mouse_down(bounds.center(), MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(opened.get(), 0, "clicking a tile while stale must be gated");
        assert!(
            wall.read_with(cx, |w, _| w.menu_open.is_none()),
            "right-clicking a tile while stale must not open its menu"
        );
        // Clicking an unselected tile must not clear keyboard selection while stale.
        if let Some(other) = wall.read_with(cx, |w, _| w.art_bounds(first_visible + 1)) {
            cx.simulate_click(other.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            assert!(
                wall.read_with(cx, |w, _| w.selected.is_some()),
                "clicking an unselected tile while stale must preserve selection"
            );
        }

        // Same server + library reconnects (even if server.status failed so hub is None):
        // clears stale, keeps exact scroll and live selection, refreshes in place.
        *fake
            .locate_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(first_visible as u64);
        let mut next = Net::satellite(fake.client(), true);
        next.hub = None;
        let next = Arc::new(next);
        fake.catalog_revision.store(2, Ordering::SeqCst);
        link.update(cx, |link, cx| {
            link.state = State::Connected(Arc::clone(&next));
            cx.emit(LinkEvent::Connected(next));
            cx.notify();
        });
        cx.run_until_parked();
        wall.read_with(cx, |w, _| {
            assert!(!w.is_stale());
            assert!(w.open);
            assert_eq!(w.top, 300.);
            assert!(
                w.selected
                    .as_ref()
                    .is_some_and(|s| s.epoch == w.epoch && s.revision == w.revision),
                "selection must stay usable immediately after reconnect"
            );
        });
        cx.executor().advance_clock(Duration::from_secs(2));
        until(&wall, &fake, cx, |w| {
            w.revision == 2 && w.replacing.is_none()
        });
        draw(&wall, &fake, 1, cx);
        wall.read_with(cx, |w, _| {
            assert!(w.open);
            assert_eq!(w.top, 300.);
        });
    }

    #[gpui::test]
    fn orderly_restart_keeps_wall_during_grace_and_expires_after_5s(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        let art = Id::from_bytes([9; 16]);
        wall.update(cx, |w, cx| {
            let img = Arc::new(gpui::RenderImage::new([image::Frame::new(
                image::RgbaImage::new(2, 2),
            )]));
            w.covers.land(
                crate::covers::Arrived::Ready {
                    art,
                    px: 256,
                    image: img,
                    color: gpui::Rgba::default(),
                    bytes: 16,
                },
                256,
                |_| true,
                1,
                cx,
            );
        });
        assert!(wall.read_with(cx, |w, _| w.covers.image(art).is_some()));

        let link = wall.read_with(cx, |w, _| w.link.clone());
        link.update(cx, |link, cx| {
            link.state = State::Away {
                why: Why::Lost,
                message: None,
                data_dir: None,
            };
            cx.emit(LinkEvent::Away);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(wall.read_with(cx, |w, _| w.is_stale() && w.covers.image(art).is_some()));

        // Orderly restart emits LinkEvent::Away on failed look attempts
        // (Unreachable / NotRunning / Starting): stays kept inside the 5s grace.
        for why in [Why::Unreachable, Why::NotRunning, Why::Starting] {
            link.update(cx, |link, cx| {
                link.state = State::Away {
                    why,
                    message: None,
                    data_dir: None,
                };
                cx.emit(LinkEvent::Away);
                cx.notify();
            });
            cx.run_until_parked();
            assert!(wall.read_with(cx, |w, _| w.is_stale()), "kept on {why:?}");
        }

        // Once RECONNECT_GRACE elapses without reconnecting, the wall invalidates
        // and drains decoded artwork.
        cx.executor()
            .advance_clock(RECONNECT_GRACE + Duration::from_millis(50));
        cx.run_until_parked();
        wall.read_with(cx, |w, cx| {
            assert!(!w.is_stale());
            assert!(!w.open);
            assert!(w.pages.is_empty());
            assert!(
                w.covers.image(art).is_none(),
                "grace expiry must drain covers"
            );
            assert!(w.reconnecting_name(link.read(cx)).is_none());
        });

        // Reconnect, drop again, and verify terminal errors invalidate immediately.
        let again = Arc::new(Net::satellite(fake.client(), true));
        link.update(cx, |link, cx| {
            link.state = State::Connected(Arc::clone(&again));
            cx.emit(LinkEvent::Connected(again));
            cx.notify();
        });
        until(&wall, &fake, cx, |w| read(w) == PAGES);
        link.update(cx, |link, cx| {
            link.state = State::Away {
                why: Why::Lost,
                message: None,
                data_dir: None,
            };
            cx.emit(LinkEvent::Away);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(wall.read_with(cx, |w, _| w.is_stale()));
        link.update(cx, |link, cx| {
            link.state = State::Away {
                why: Why::Incompatible,
                message: None,
                data_dir: None,
            };
            cx.emit(LinkEvent::Away);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(wall.read_with(cx, |w, _| !w.is_stale() && !w.open));
    }

    #[gpui::test]
    fn back_navigation_while_stale_clears_kept_state_for_launch_view(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        let artists_visit = wall.update(cx, |w, _| w.visit());

        wall.update(cx, |w, cx| w.collection(WallKind::Albums, cx));
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        draw(&wall, &fake, 1, cx);
        let art = Id::from_bytes([10; 16]);
        wall.update(cx, |w, cx| {
            let img = Arc::new(gpui::RenderImage::new([image::Frame::new(
                image::RgbaImage::new(2, 2),
            )]));
            w.covers.land(
                crate::covers::Arrived::Ready {
                    art,
                    px: 256,
                    image: img,
                    color: gpui::Rgba::default(),
                    bytes: 16,
                },
                256,
                |_| true,
                1,
                cx,
            );
        });

        let link = wall.read_with(cx, |w, _| w.link.clone());
        link.update(cx, |link, cx| {
            link.state = State::Away {
                why: Why::Lost,
                message: None,
                data_dir: None,
            };
            cx.emit(LinkEvent::Away);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(wall.read_with(cx, |w, _| w.is_stale() && w.covers.image(art).is_some()));

        // Restoring an earlier visit while stale clears kept state and drains
        // covers so the launch view takes over cleanly.
        wall.update(cx, |w, cx| w.restore(&artists_visit, cx));
        wall.read_with(cx, |w, cx| {
            assert!(!w.is_stale());
            assert!(!w.listed());
            assert!(
                w.covers.image(art).is_none(),
                "reset while stale must drain covers"
            );
            assert!(w.reconnecting_name(link.read(cx)).is_none());
        });
    }

    #[gpui::test]
    fn reconnect_to_different_library_invalidates_kept_wall(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let lib1 = ritornel_contract::LibraryId::from(Id::from_bytes([11; 16]));
        let lib2 = ritornel_contract::LibraryId::from(Id::from_bytes([22; 16]));
        let (wall, cx) = wall(
            Net::satellite(fake.client(), true).with_library_id(lib1),
            cx,
        );
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        wall.update(cx, |wall, cx| {
            wall.top = 300.;
            cx.notify();
        });
        draw(&wall, &fake, 1, cx);

        let link = wall.read_with(cx, |w, _| w.link.clone());
        link.update(cx, |link, cx| {
            link.state = State::Away {
                why: Why::Lost,
                message: None,
                data_dir: None,
            };
            cx.emit(LinkEvent::Away);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(wall.read_with(cx, |w, _| w.is_stale() && w.top == 300.));

        // Reconnect reporting a different library_id invalidates cached pages and scroll.
        let other = Arc::new(Net::satellite(fake.client(), true).with_library_id(lib2));
        link.update(cx, |link, cx| {
            link.state = State::Connected(Arc::clone(&other));
            cx.emit(LinkEvent::Connected(other));
            cx.notify();
        });
        wall.read_with(cx, |w, _| {
            assert!(!w.is_stale());
            assert!(!w.open);
            assert!(w.pages.is_empty());
            assert_eq!(w.top, 0.);
        });
        until(&wall, &fake, cx, |w| read(w) == PAGES);
    }

    #[gpui::test]
    fn brief_reconnect_invalidates_when_server_prepares_or_stops(cx: &mut gpui::TestAppContext) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);
        draw(&wall, &fake, 1, cx);
        let art = Id::from_bytes([12; 16]);
        wall.update(cx, |w, cx| {
            let img = Arc::new(gpui::RenderImage::new([image::Frame::new(
                image::RgbaImage::new(2, 2),
            )]));
            w.covers.land(
                crate::covers::Arrived::Ready {
                    art,
                    px: 256,
                    image: img,
                    color: gpui::Rgba::default(),
                    bytes: 16,
                },
                256,
                |_| true,
                1,
                cx,
            );
        });

        let link = wall.read_with(cx, |w, _| w.link.clone());
        link.update(cx, |link, cx| {
            link.state = State::Away {
                why: Why::Lost,
                message: None,
                data_dir: None,
            };
            cx.emit(LinkEvent::Away);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(wall.read_with(cx, |w, _| w.is_stale() && w.covers.image(art).is_some()));

        // Server starts preparing an upgrade: drop the stale wall so the update screen shows.
        link.update(cx, |link, cx| {
            link.preparing = Some(ritornel_contract::local::PreparingStatus {
                step: ritornel_contract::local::Preparing::Migration,
                phase: ritornel_contract::local::PreparingPhase::Catalog,
                done: Some(10),
                total: Some(100),
            });
            cx.notify();
        });
        cx.run_until_parked();
        wall.read_with(cx, |w, cx| {
            assert!(!w.is_stale());
            assert!(!w.open);
            assert!(w.pages.is_empty());
            assert!(
                w.covers.image(art).is_none(),
                "preparing invalidation must drain covers"
            );
            assert!(w.reconnecting_name(link.read(cx)).is_none());
        });
    }

    #[test]
    fn wall_type_to_jump_accepts_combining_and_multichar_text() {
        assert!(!accepts_typed_text("", " "));
        assert!(accepts_typed_text("a", " "));
        assert!(accepts_typed_text("", "e\u{0301}"));
        assert!(accepts_typed_text("e", "\u{0301}"));
        assert!(!accepts_typed_text("", "\u{0301}"));
        assert!(accepts_typed_text("", "க்"));
        assert!(accepts_typed_text("", "க் க"));
        assert!(!accepts_typed_text("", "/"));
        assert!(!accepts_typed_text("a", "\n"));
    }

    #[gpui::test]
    fn wall_type_to_jump_handles_combining_input_and_grapheme_backspace(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |wall| read(wall) == PAGES);

        let key_down = |key: &str, key_char: Option<&str>| gpui::KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers::none(),
                key: key.to_owned(),
                key_char: key_char.map(str::to_owned),
            },
            is_held: false,
            prefer_character_input: false,
        };

        wall.update_in(cx, |wall, window, cx| {
            assert!(wall.key(&key_down("c", Some("C")), window, cx));
            assert!(wall.key(&key_down("e", Some("e\u{0301}")), window, cx));
            assert_eq!(wall.typed, "Ce\u{0301}");
            assert!(wall.key(&key_down("backspace", None), window, cx));
            assert_eq!(wall.typed, "C");
            assert!(wall.key(&key_down("k", Some("க்")), window, cx));
            assert_eq!(wall.typed, "Cக்");
            assert!(wall.key(&key_down("backspace", None), window, cx));
            assert_eq!(wall.typed, "C");
        });
    }

    #[gpui::test]
    fn filter_panel_keeps_groups_while_composing_ime_preedit(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler as _;

        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| w.by_release(RecordType::Ep, cx));
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        let search = cx
            .debug_bounds("find-filter")
            .unwrap_or_else(|| unreachable!());
        cx.simulate_click(search.center(), gpui::Modifiers::none());
        let before = fake
            .queries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();

        wall.update_in(cx, |w, window, cx| {
            let (field, _) = w.filter_search.as_ref().unwrap_or_else(|| unreachable!());
            field.update(cx, |f, cx| {
                f.replace_and_mark_text_in_range(None, "やまだ", None, window, cx);
                assert_eq!(f.committed_text().as_ref(), "");
            });
        });
        draw(&wall, &fake, 1, cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        assert!(
            fake.queries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(before..)
                .unwrap_or_default()
                .iter()
                .all(|(method, _)| method != "artists.list"),
            "composing preedit must not query artists.list"
        );

        // Committing the preedit triggers the artist query.
        wall.update_in(cx, |w, window, cx| {
            let (field, _) = w.filter_search.as_ref().unwrap_or_else(|| unreachable!());
            field.update(cx, |f, cx| {
                f.replace_text_in_range(None, "山田", window, cx);
            });
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        until(&wall, &fake, cx, |w| w.panel.artist_request.is_none());
        let queries = fake
            .queries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(queries.iter().any(|(method, params)| {
            method == "artists.list" && params.get("text").and_then(Value::as_str) == Some("山田")
        }));
    }

    #[gpui::test]
    fn wall_leave_while_composing_in_filter_search_discards_ime(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler as _;

        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        wall.update(cx, |w, cx| w.by_release(RecordType::Ep, cx));
        until(&wall, &fake, cx, |w| w.open);
        draw(&wall, &fake, 1, cx);
        let search = cx
            .debug_bounds("find-filter")
            .unwrap_or_else(|| unreachable!());
        cx.simulate_click(search.center(), gpui::Modifiers::none());
        draw(&wall, &fake, 1, cx);

        wall.update_in(cx, |w, window, cx| {
            let (field, _) = w.filter_search.as_ref().unwrap_or_else(|| unreachable!());
            field.update(cx, |f, cx| {
                f.replace_and_mark_text_in_range(None, "やまだ", None, window, cx);
            });
        });
        draw(&wall, &fake, 1, cx);
        let _ = crate::platform::take_discard_marked_text_count();

        wall.update(cx, |w, cx| {
            let _ = w.leave(cx);
        });
        cx.run_until_parked();
        assert_eq!(
            crate::platform::take_discard_marked_text_count(),
            1,
            "Wall::leave while composing must discard the OS IME session even without &Window"
        );
    }

    #[gpui::test]
    fn scrolled_clip_matches_painted_header_across_states_and_scales(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Fake::default();
        let (wall, cx) = wall(Net::satellite(fake.client(), true), cx);
        until(&wall, &fake, cx, |w| w.open && read(w) == PAGES);
        wall.update(cx, |w, _| {
            w.letters = true;
            w.sections = vec![("A".into(), 0), ("B".into(), 6)];
            w.layout = None;
        });
        draw(&wall, &fake, 1, cx);

        let assert_seam = |label: &str,
                           scale: f32,
                           exact: bool,
                           expect_straddling: bool,
                           cx: &mut gpui::VisualTestContext| {
            let header = cx
                .debug_bounds("library-header")
                .unwrap_or_else(|| unreachable!("{label} @{scale}x: library-header missing"));
            let clip = cx
                .debug_bounds("wall-scrolled")
                .unwrap_or_else(|| unreachable!("{label} @{scale}x: wall-scrolled missing"));
            let gap_dp = (f32::from(clip.top()) - f32::from(header.bottom())) * scale;
            let max_gap = if exact { 1e-3 } else { 1. + 1e-3 };
            assert!(
                gap_dp >= -1e-3 && gap_dp <= max_gap,
                "{label} @{scale}x: clip top {:?} vs header bottom {:?} (diff {gap_dp:.3} dp)",
                clip.top(),
                header.bottom(),
            );
            if !expect_straddling {
                return;
            }
            cx.update(|window, _| {
                let scene = window.rendered_scene();
                let header_scaled = header.scale(scale);
                let header_bottom = header_scaled.bottom();
                let header_idx = scene
                    .quads
                    .iter()
                    .position(|q| {
                        (q.bounds.origin.x - header_scaled.origin.x).0.abs() < 1.
                            && (q.bounds.origin.y - header_scaled.origin.y).0.abs() < 1.
                            && (q.bounds.size.width - header_scaled.size.width).0.abs() < 1.
                            && (q.bounds.size.height - header_scaled.size.height).0.abs() < 1.
                    })
                    .unwrap_or_else(|| unreachable!("{label} @{scale}x: header quad missing"));

                let mut min_straddling_mask_top: Option<f32> = None;
                for q in scene.quads.iter().take(header_idx) {
                    if q.bounds.size.width.0 >= header_scaled.size.width.0 - 1. {
                        continue;
                    }
                    let visible = q.bounds.intersect(&q.content_mask.bounds);
                    assert!(
                        visible.is_empty() || visible.top().0 >= header_bottom.0 - 1e-3,
                        "{label} @{scale}x: scrolled quad painted inside header: \
                         bounds={:?}, mask={:?}, header_bottom={header_bottom:?}",
                        q.bounds,
                        q.content_mask.bounds,
                    );
                    if !visible.is_empty()
                        && q.bounds.top() < header_bottom
                        && q.bounds.bottom().0 > header_bottom.0 + 2. * scale
                    {
                        let top = q.content_mask.bounds.top().0;
                        min_straddling_mask_top =
                            Some(min_straddling_mask_top.map_or(top, |m| m.min(top)));
                    }
                }
                assert!(
                    min_straddling_mask_top.is_some(),
                    "{label} @{scale}x: expected scrolled content straddling header bottom \
                     {header_bottom:?}"
                );
                let mask_top = min_straddling_mask_top.unwrap_or_default();
                let over_dp = mask_top - header_bottom.0;
                assert!(
                    over_dp >= -1e-3 && over_dp <= max_gap,
                    "{label} @{scale}x: straddling quad clip mismatch ({over_dp:.2} dp): \
                     mask_top={mask_top}, header_bottom={header_bottom:?}",
                );
            });
        };

        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            cx.simulate_scale_factor_change(scale);

            // Artists: at rest, fractional mid-collapse heights, and collapsed.
            wall.update(cx, |w, cx| {
                cx.set_reduce_motion(true);
                w.collection(WallKind::Artists, cx);
                w.panel.lists = ritornel_contract::ListSupport::all();
            });
            until(&wall, &fake, cx, |w| {
                w.open && w.kind == WallKind::Artists && read(w) > 0
            });
            for top in [0., 0.3, 5.25, 12.3, 12.7, 19.6, 23.9, 90.] {
                wall.update(cx, |w, _| w.top = top);
                draw(&wall, &fake, 1, cx);
                let exact = top == 0. || top >= 24.;
                assert_seam(&format!("artists top={top}"), scale, exact, top >= 90., cx);
            }

            // Filter drawer settled open (reduce motion snaps to QUICK = 204).
            wall.update(cx, |w, cx| {
                if !w.filters_open {
                    w.toggle_filters(cx);
                }
            });
            draw(&wall, &fake, 1, cx);
            let open_h = wall.read_with(cx, |w, _| w.panel_height());
            assert!(
                (open_h - 204.).abs() < 1e-3,
                "@{scale}x: expected settled open panel height 204, got {open_h}"
            );
            assert_seam("artists filters open", scale, true, true, cx);

            // Filter drawer mid-slide with both terms chip row and drawer body sliding.
            // Step the pinned frame clock in 4 ms increments across the whole slide
            // (overlapping 175 ms close and 230 ms terms open) so every fractional height
            // is checked.
            {
                let mut t = Instant::now();
                let clock = crate::moves::PinGuard::at(t);
                wall.update(cx, |w, cx| {
                    cx.set_reduce_motion(false);
                    if w.filters_open {
                        w.toggle_filters(cx);
                    }
                    w.rules = w.rules.toggle(filters::Rule::Heard(true), 0);
                    w.top = 90.;
                });
                draw(&wall, &fake, 1, cx);
                let mut saw_fractional = false;
                for ms in (4..=232).step_by(4) {
                    t += Duration::from_millis(4);
                    clock.set(t);
                    draw(&wall, &fake, 1, cx);
                    let h = wall.read_with(cx, |w, _| w.panel_height());
                    if h > 0. && h < 204. + 38. && h.fract().abs() > 1e-3 {
                        saw_fractional = true;
                    }
                    assert_seam(
                        &format!("artists filters sweep +{ms}ms"),
                        scale,
                        false,
                        true,
                        cx,
                    );
                }
                assert!(
                    saw_fractional,
                    "@{scale}x: expected fractional mid-slide panel height during sweep"
                );
                let settled_h = wall.read_with(cx, |w, _| w.panel_height());
                assert!(
                    (settled_h - 38.).abs() < 1e-3,
                    "@{scale}x: expected settled terms height 38 after sweep, got {settled_h}"
                );
            }

            // Close filters before testing Songs with its column header strip.
            wall.update(cx, |w, cx| {
                cx.set_reduce_motion(true);
                w.rules = filters::Rules::default();
                if w.filters_open {
                    w.toggle_filters(cx);
                }
                w.collection(WallKind::Songs, cx);
            });
            until(&wall, &fake, cx, |w| {
                w.open && w.kind == WallKind::Songs && read(w) > 0
            });
            for top in [0., 12.3, 200.] {
                wall.update(cx, |w, _| w.top = top);
                draw(&wall, &fake, 1, cx);
                let exact = top == 0. || top >= 24.;
                assert_seam(&format!("songs top={top}"), scale, exact, false, cx);
            }
            let header = cx
                .debug_bounds("library-header")
                .unwrap_or_else(|| unreachable!("songs library-header missing"));
            let straddling = [
                "song-0", "song-1", "song-2", "song-3", "song-4", "song-5", "song-6", "song-7",
            ]
            .into_iter()
            .enumerate()
            .find_map(|(i, id)| {
                cx.debug_bounds(id)
                    .filter(|b| b.top() < header.bottom() && b.bottom() > header.bottom() + px(2.))
                    .map(|_| i)
            });
            assert!(
                straddling.is_some(),
                "@{scale}x: expected a song row straddling behind the pinned header"
            );
            let straddling = straddling.unwrap_or_default();
            // Select the straddling song row so it paints a quad across the seam.
            wall.update(cx, |w, _| {
                if let Some(Row::Song(song)) = w.entry(straddling) {
                    let track = song.track_id;
                    w.selected = Some(Selected {
                        id: track.into(),
                        subject: Subject::Song(track),
                        index: straddling,
                        epoch: w.epoch,
                        revision: w.revision,
                    });
                }
            });
            draw(&wall, &fake, 1, cx);
            assert_seam("songs straddling row", scale, true, true, cx);
            wall.update(cx, |w, _| w.selected = None);
        }
    }
}

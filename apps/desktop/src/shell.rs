//! The window: the frame, the wall or a page in it, the wash borrowed from
//! the page's cover behind everything, and the cover that travels between
//! pages. Page transitions are staged through `moves.rs`: the page left
//! fades out under the one that arrives, which waits to be ready before it
//! hops into place. Lean back lies over all of it while it is open
//! (`lean.rs`).
//!
//! Up next is a card at the right (`upnext.rs`). With room it moves the
//! page over, and stays as you go about; in a window narrower than 1180
//! points it lies over the page and closes when you go somewhere.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    AnyElement, AppContext, Bounds, Context, Entity, FocusHandle, Hsla, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, Pixels, Render, RenderImage, SharedString, Styled,
    StyledImage, Subscription, Window, div, img, linear_color_stop, linear_gradient, px,
};

use gpui::NavigationDirection::{self, Back as Previous, Forward as Next};

use crate::album::{Album, AlbumEvent};
use crate::artist::{Artist, ArtistEvent};
use crate::bar::{PlayerBar, ScrubBar, ScrubSlot, scrub_overlay};
use crate::devices::{Devices, DevicesPage};
use crate::frame::{self, Back, Find, Forward, LeanBack, ToggleUpNext};
use crate::frost;
#[cfg(test)]
use crate::history::HistoryWhen;
use crate::history::{HistoryEvent, HistoryPage, HistoryVisit};
use crate::link::Link;
use crate::moves::{self, Arrival, Phase};
use crate::notices::Notices;
use crate::player::Player;
use crate::record::{Landings, Lift};
use crate::search::{SearchBox, SearchEvent};
use crate::stage::{History, Place, Tab};
use crate::theme;
use crate::upnext::{self, UpNextCard};
use crate::wall::{
    Choice, OpenAlbum, PLAYER_BAR, Subject, TITLE_BAR, TileRow, Visit, Wall, WallKind,
};
use ritornel_contract::{Id, LibrarySubject, SkipDirection};

/// Where a cover is going, known once the page it goes to is ready.
enum Target {
    /// The large cover of an album page.
    Album(Entity<Album>),
    /// A tile tracked through layout and catalog changes.
    Wall(Subject),
    /// A record on a page, as its landings know it.
    Landing(Rc<Landings>, Id),
    /// An artist's portrait at the right end of their banner.
    Portrait(Entity<Artist>),
    /// Nowhere: it fades where it stands.
    Nowhere,
}

/// What a flying cover hides while it flies, shown again when it is done.
#[derive(Clone)]
enum Hidden {
    Wall,
    Landing(Rc<Landings>),
    Album(Entity<Album>),
    Portrait(Entity<Artist>),
}

/// A cover travelling between pages (`motion.ts`, `Flight`).
struct Carry {
    image: Option<Arc<RenderImage>>,
    ground: (Hsla, Hsla),
    from: Bounds<Pixels>,
    /// Its corners where it starts and where it lands.
    radius: (f32, f32),
    /// An artist's picture, which is round on the wall and their portrait
    /// on their page: whether each end is round, and the picture at the end
    /// it flies to, which comes in over the one it leaves on the way.
    round: (bool, bool),
    /// How much of an album page's cover shadow each end casts: that cover
    /// casts it all, and a tile none.
    shadow: (f32, f32),
    to_image: Option<Arc<RenderImage>>,
    target: Target,
    phase: Phase,
    back: bool,
    hidden: Vec<Hidden>,
    /// When it started, and each frame it was drawn, for the trace.
    started: Instant,
    frames: Vec<Instant>,
}

/// Where an album's cover came from, for it to travel back to on Back.
#[derive(Clone)]
pub(crate) enum Came {
    /// A tile of the wall.
    Wall,
    /// A record on another page: its landings know where.
    Page(Rc<Landings>),
}

/// A cover's take-off: where it came from, where it was, and its colour.
pub(crate) struct Takeoff {
    pub came: Came,
    pub from: Bounds<Pixels>,
    pub ground: (Hsla, Hsla),
}

/// A page of the window, kept whole in the way back.
pub(crate) enum Page {
    /// The Library: its wall is one entity per main window; visits restore it.
    Library { visit: Rc<Visit>, detour: bool },
    /// An album's page.
    Album {
        album: Entity<Album>,
        events: Option<Subscription>,
    },
    /// An artist's page, and whether it was opened from their tile on the
    /// wall, for their picture to travel back to.
    Artist {
        artist: Entity<Artist>,
        from_wall: bool,
        events: Option<Subscription>,
    },
    /// History: one entity per main window; visits carry `{what, when}`,
    /// lens, expansion, and scroll.
    History(HistoryVisit),
    /// The devices, and the page of the one chosen.
    Devices(Entity<DevicesPage>),
    /// A tab whose page is not built yet.
    NotBuilt(Tab),
}

impl Page {
    fn is_gone(&self, cx: &gpui::App) -> bool {
        match self {
            Self::Album { album, .. } => album.read(cx).is_gone(),
            Self::Artist { artist, .. } => artist.read(cx).is_gone(),
            _ => false,
        }
    }

    /// The album or artist it is about.
    fn subject(&self, cx: &gpui::App) -> Option<LibrarySubject> {
        match self {
            Self::Album { album, .. } => Some(album.read(cx).subject()),
            Self::Artist { artist, .. } => Some(LibrarySubject::Artist {
                id: artist.read(cx).artist_id.into(),
            }),
            _ => None,
        }
    }

    fn detach_events(&mut self) {
        match self {
            Self::Album { events, .. } | Self::Artist { events, .. } => *events = None,
            _ => {}
        }
    }
}

/// Notification that the server switched to a different library or hub so an
/// open shell drops navigation state from the previous library.
pub(crate) enum NavigationEvent {
    Reset,
}

struct SavedNavigation {
    pages: History<Page>,
    library: Rc<Visit>,
    collections: std::collections::HashMap<WallKind, Rc<Visit>>,
    history_visit: HistoryVisit,
}

/// App-lifetime holder for the main window's navigation state (current page,
/// Back/Forward visit history, and Library visits) across closing and
/// reopening the main window on macOS.
pub(crate) struct Navigation {
    saved: Option<SavedNavigation>,
    holds: bool,
    library_id: Option<ritornel_contract::LibraryId>,
    _link: Subscription,
}

impl gpui::EventEmitter<NavigationEvent> for Navigation {}

impl Navigation {
    pub(crate) fn new(link: &Entity<Link>, cx: &mut Context<Self>) -> Self {
        let (holds, library_id) = link
            .read(cx)
            .net()
            .map_or((false, None), |net| (net.holds, net.library_id));
        let followed = cx.subscribe(
            link,
            |nav: &mut Self, _, event: &crate::link::LinkEvent, cx| {
                let net = match event {
                    crate::link::LinkEvent::Connected(net)
                    | crate::link::LinkEvent::Restated(net) => net,
                    _ => return,
                };
                let switched = crate::net::library_switched(nav.holds, nav.library_id, net);
                nav.library_id = if switched || !nav.holds {
                    net.library_id
                } else {
                    net.library_id.or(nav.library_id)
                };
                nav.holds = net.holds;
                if switched {
                    nav.saved = None;
                    cx.emit(NavigationEvent::Reset);
                }
            },
        );
        Self {
            saved: None,
            holds,
            library_id,
            _link: followed,
        }
    }

    fn park(&mut self, saved: SavedNavigation) {
        self.saved = Some(saved);
    }

    fn take(&mut self) -> Option<SavedNavigation> {
        self.saved.take()
    }

    /// Whether reopening a closed main window will land on a Library page
    /// (and, if so, which parked visit to restore before presenting).
    pub(crate) fn reopen_target(&self, cx: &gpui::App) -> ReopenTarget {
        let Some(saved) = &self.saved else {
            return ReopenTarget::Library(None);
        };
        match saved.pages.first_surviving(|page| !page.is_gone(cx)) {
            Some(Page::Library { visit, .. }) => ReopenTarget::Library(Some(visit.clone())),
            Some(_) => ReopenTarget::Other,
            None => ReopenTarget::Library(Some(saved.library.clone())),
        }
    }

    pub(crate) fn has_saved(&self) -> bool {
        self.saved.is_some()
    }
}

/// Which page a reopened main window will show on its first frame.
pub(crate) enum ReopenTarget {
    /// Library (with an optional parked visit to pre-load before presenting).
    Library(Option<Rc<crate::wall::Visit>>),
    /// A non-Library page (Album, Artist, History, Devices) that opens at once.
    Other,
}

impl Place for Page {
    fn tab(&self) -> Tab {
        match self {
            Self::Library { .. } | Self::Album { .. } | Self::Artist { .. } => Tab::Library,
            Self::History(_) => Tab::History,
            Self::Devices(_) => Tab::Devices,
            Self::NotBuilt(tab) => *tab,
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Library { visit, detour },
                Self::Library {
                    visit: other,
                    detour: linked,
                },
            ) => visit.same_view(other) && detour == linked,
            (Self::Album { album, .. }, Self::Album { album: other, .. }) => album == other,
            (Self::Artist { artist, .. }, Self::Artist { artist: other, .. }) => artist == other,
            (Self::History(a), Self::History(b)) => a.same_position(b),
            (Self::Devices(_), Self::Devices(_)) => true,
            (Self::NotBuilt(tab), Self::NotBuilt(other)) => tab == other,
            _ => false,
        }
    }
}

/// What is drawn for a page: it outlives the page while that leaves.
#[derive(Clone)]
enum Shown {
    Wall,
    Album(Entity<Album>),
    Artist(Entity<Artist>),
    History(Entity<HistoryPage>),
    Devices(Entity<DevicesPage>),
    NotBuilt(Tab),
}

impl Shown {
    fn of(page: &Page, history: &Entity<HistoryPage>) -> Self {
        match page {
            Page::Library { .. } => Self::Wall,
            Page::Album { album, .. } => Self::Album(album.clone()),
            Page::Artist { artist, .. } => Self::Artist(artist.clone()),
            Page::History(_) => Self::History(history.clone()),
            Page::Devices(devices) => Self::Devices(devices.clone()),
            Page::NotBuilt(tab) => Self::NotBuilt(*tab),
        }
    }

    /// An artist's page and an album's have a banner.
    fn bannered(&self) -> bool {
        matches!(self, Self::Album(_) | Self::Artist(_))
    }

    /// How far it is scrolled.
    fn top(&self, cx: &gpui::App) -> f32 {
        match self {
            Self::Album(album) => album.read(cx).scroll.read(cx).top(),
            Self::Artist(artist) => artist.read(cx).scroll.read(cx).top(),
            Self::History(history) => history.read(cx).scroll.read(cx).top(),
            Self::Devices(devices) => devices.read(cx).top,
            _ => 0.,
        }
    }

    /// Whether it is ready to be seen.
    fn ready(&self, cx: &gpui::App) -> bool {
        match self {
            Self::Album(album) => album.read(cx).ready(),
            Self::Artist(artist) => artist.read(cx).ready(),
            Self::History(history) => history.read(cx).ready(),
            Self::Devices(devices) => devices.read(cx).ready(cx),
            Self::Wall | Self::NotBuilt(_) => true,
        }
    }

    /// The colour it borrows, when its picture is there: its key and its picture.
    fn wash(&self, cx: &gpui::App) -> Option<(String, Arc<RenderImage>)> {
        match self {
            Self::Album(album) => {
                let album = album.read(cx);
                Some((album.wash_key(), Arc::clone(&album.blur.as_ref()?.0)))
            }
            Self::Artist(artist) => {
                let artist = artist.read(cx);
                Some((artist.wash_key(), Arc::clone(&artist.blur.as_ref()?.0)))
            }
            _ => None,
        }
    }

    /// Tells the page whether it is the one on screen or behind another,
    /// kept for Back.
    fn seen(&self, seen: bool, cx: &mut gpui::App) {
        match self {
            Self::Album(album) => album.update(cx, |album, cx| album.seen(seen, cx)),
            Self::Artist(artist) => artist.update(cx, |artist, cx| artist.seen(seen, cx)),
            Self::History(history) => history.update(cx, |history, cx| history.seen(seen, cx)),
            Self::Devices(devices) => devices.update(cx, |devices, cx| devices.seen(seen, cx)),
            _ => {}
        }
    }

    /// Sets how its parts show, for a page with a banner.
    fn look(&self, look: moves::Look, cx: &mut gpui::App) {
        match self {
            Self::Album(album) => album.update(cx, |album, _| album.look = look),
            Self::Artist(artist) => artist.update(cx, |artist, _| artist.look = look),
            _ => {}
        }
    }

    fn element(&self, wall: &Entity<Wall>, height: f32) -> AnyElement {
        match self {
            Self::Wall => wall.clone().into_any_element(),
            Self::Album(album) => album.clone().into_any_element(),
            Self::Artist(artist) => artist.clone().into_any_element(),
            Self::History(history) => history.clone().into_any_element(),
            Self::Devices(devices) => devices.clone().into_any_element(),
            Self::NotBuilt(tab) => crate::blank::not_built(*tab, height - TITLE_BAR - PLAYER_BAR),
        }
    }
}

/// Up next's card while it is shown: when it began to fly in, and when it
/// began to fly out once it is closed.
struct Card {
    card: Entity<UpNextCard>,
    opened: Instant,
    closing: Option<Instant>,
}

/// One colour borrowed for the background wash, as it came up.
struct Tint {
    key: String,
    image: Arc<RenderImage>,
    since: Instant,
}

pub(crate) struct Shell {
    link: Entity<Link>,
    pub wall: Entity<Wall>,
    history: Entity<HistoryPage>,
    pub player: Entity<Player>,
    /// What the window says for a moment, over the player bar.
    pub(crate) notices: Entity<Notices>,
    pub(crate) artwork: Entity<crate::artwork::Artwork>,
    /// Where the music plays, and the bar's picker of places.
    places: Entity<crate::places::Places>,
    /// The devices music is synced to, followed whatever page is open.
    devices: Entity<Devices>,
    /// App-lifetime navigation holder so closing and reopening the main window
    /// restores the page, visit history, and scroll positions.
    nav: Entity<Navigation>,
    bar: Entity<PlayerBar>,
    search: Entity<SearchBox>,
    pub(crate) pages: History<Page>,
    /// Last explicit Library choice, independent of links and history traversal.
    library: Rc<Visit>,
    collections: std::collections::HashMap<WallKind, Rc<Visit>>,
    /// Last History visit left on the History tab, restored when returning from another tab.
    history_visit: HistoryVisit,
    _choice: Subscription,
    _song: Subscription,
    _history: Subscription,
    /// Launch, loading, update, and satellite-hub waiting state for the wall.
    launch: crate::launch::Stage,
    /// Whether the pointer is on the title bar's connection, which then
    /// says how the library is reached.
    connection_hovered: bool,
    /// Last measured window bounds of the title bar's connection label.
    connection_bounds: Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    /// This window's ID, for dismissing transient overlays on navigation.
    window_id: gpui::WindowId,
    /// How the page now open arrives.
    arrival: Arrival,
    /// The page fading out, and how visible it was when we left it.
    leaving: Option<(Shown, f32)>,
    /// The colours borrowed, the last on top; and when they began to ebb.
    tints: Vec<Tint>,
    ebbing: Option<Instant>,
    carry: Option<Carry>,
    card: Option<Card>,
    /// When each frame of the change of page now under way was drawn, for
    /// the trace.
    move_frames: Vec<Instant>,
    /// Lean back, while it is open, its events, and its modal focus guards.
    lean: Option<(Entity<crate::lean::LeanBack>, [Subscription; 4])>,
    /// The window's size as last drawn.
    width: f32,
    height: f32,
    /// A devices page just left, whose field may have the keys still: it is
    /// not drawn any more where motion is reduced, and cannot give them back.
    left_devices: Option<Entity<DevicesPage>>,
    focus: FocusHandle,
    _open: Subscription,
    _wall_ready: Subscription,
    _to_artist: Subscription,
    _from_bar: Subscription,
    _search: Subscription,
    _link: Subscription,
    _player: Subscription,
    _notices: Subscription,
    _devices: Subscription,
    _nav: Subscription,
    #[cfg(test)]
    pub(crate) renders: usize,
}

/// App-lifetime state shared across main-window lifecycles (macOS Dock reopen).
#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) link: Entity<Link>,
    pub(crate) player: Entity<Player>,
    pub(crate) notices: Entity<Notices>,
    artwork: Entity<crate::artwork::Artwork>,
    pub(crate) places: Entity<crate::places::Places>,
    pub(crate) devices: Entity<Devices>,
    pub(crate) nav: Entity<Navigation>,
}

impl AppState {
    pub(crate) fn new(link: Entity<Link>, cx: &mut gpui::App) -> Self {
        let notices = cx.new(|_| Notices::default());
        let artwork = cx.new(|cx| crate::artwork::Artwork::new(link.clone(), notices.clone(), cx));
        let player = cx.new(|cx| Player::new(&link, notices.clone(), cx));
        let places =
            cx.new(|cx| crate::places::Places::new(&link, player.clone(), notices.clone(), cx));
        let devices = cx.new(|cx| Devices::new(&link, notices.clone(), cx));
        let nav = cx.new(|cx| Navigation::new(&link, cx));
        Self {
            link,
            player,
            notices,
            artwork,
            places,
            devices,
            nav,
        }
    }
}

/// Main window root view. Keeps [`Shell`] behind a cached view boundary while
/// rendering [`ScrubBar`] as a sibling at `PlayerBar`'s flex-laid-out slot so
/// the playback ticker re-renders only `ScrubBar`.
///
/// GPUI leaves what a cached view draws again out of the frame's accessibility
/// tree, so once a program has read the window `Shell` is rendered with every
/// frame. On macOS and Windows GPUI is not told when the reading ends, so that
/// lasts until the window closes.
pub(crate) struct MainWindow {
    pub(crate) shell: Entity<Shell>,
    pub(crate) scrub: Entity<ScrubBar>,
    slot: ScrubSlot,
    /// Stands in for `Window::is_a11y_active`, which GPUI's test window never is.
    #[cfg(test)]
    reader: bool,
}

impl MainWindow {
    pub(crate) fn new(
        state: AppState,
        wall: Entity<Wall>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&state.artwork, |_, _, cx| cx.notify()).detach();
        let slot = ScrubSlot::default();
        let shell = cx.new(|cx| Shell::new(state, wall, window, cx));
        let scrub = shell.update(cx, |shell, cx| shell.host_scrub(slot.clone(), cx));
        cx.on_release(|main, cx| {
            main.shell.update(cx, |shell, cx| shell.close_window(cx));
        })
        .detach();
        Self {
            shell,
            scrub,
            slot,
            #[cfg(test)]
            reader: false,
        }
    }
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(feature = "dev-tools")]
        crate::script::frame();
        crate::covers::flush_dropped(window, cx);
        let full = gpui::StyleRefinement::default().size_full();
        let shell = self.shell.read(cx);
        let focus = shell.focus.clone();
        let chooser = shell.artwork.read(cx).chooser();
        let reader = window.is_a11y_active();
        #[cfg(test)]
        let reader = reader || self.reader;
        self.scrub.update(cx, |scrub, _| scrub.whole_page = reader);
        let page = if reader {
            self.shell.clone().into_element()
        } else {
            self.shell.clone().cached(full)
        };
        let main = div()
            .id("shell")
            .track_focus(&focus)
            .key_context("Ritornel")
            .on_action(window.listener_for(&self.shell, |s, _: &Back, w, cx| s.back(w, cx)))
            .on_action(
                window.listener_for(&self.shell, |s, _: &Forward, w, cx| s.travel(Next, w, cx)),
            )
            // Disabled while Lean back is open or closing.
            .on_action(
                window.listener_for(&self.shell, |s, _: &ToggleUpNext, _, cx| {
                    if s.lean.is_none() {
                        s.toggle_card(None, cx);
                    }
                }),
            )
            .on_action(window.listener_for(&self.shell, |s, _: &Find, w, cx| {
                s.clear_lean(w, cx);
                s.search.update(cx, |search, cx| search.find(w, cx));
            }))
            .on_action(
                window.listener_for(&self.shell, |s, _: &LeanBack, w, cx| s.toggle_lean(w, cx)),
            )
            .relative()
            .size_full()
            .capture_any_mouse_down(
                window.listener_for(&self.shell, |s, _, w, cx| s.clear_button_focus(w, cx)),
            )
            // Keep this bubble-only so Lean back's keystroke interceptor stops
            // stray keys before any descendant capture/bubble handler runs.
            .on_key_down(window.listener_for(&self.shell, Shell::window_key))
            .child(page)
            .child(scrub_overlay(self.scrub.clone(), self.slot.clone()))
            .children(crate::sandbox::line(cx));
        // A sibling of the shortcut scope so the modal owns the keys.
        div().relative().size_full().child(main).children(chooser)
    }
}

impl Shell {
    pub(crate) fn new(
        state: AppState,
        wall: Entity<Wall>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let AppState {
            link,
            player,
            notices,
            artwork,
            places,
            devices,
            nav,
        } = state;
        let open = cx.subscribe_in(&wall, window, Self::on_open);
        let wall_ready = cx.subscribe(&wall, |_, _, _: &crate::wall::WallReady, cx| cx.notify());
        let choice = cx.subscribe_in(&wall, window, Self::chosen);
        let song = cx.subscribe_in(
            &wall,
            window,
            |shell: &mut Self, _, event: &crate::wall::OpenSong, window, cx| {
                shell.open_album(event.row.clone(), None, None, window, cx);
                if let Some(album) = shell.album_page() {
                    album.update(cx, |album, cx| album.mark(event.track, cx));
                }
            },
        );
        let to_artist = cx.subscribe_in(
            &wall,
            window,
            |shell: &mut Self, _, event: &crate::wall::OpenArtist, window, cx| {
                shell.open_artist(event.artist, event.name.clone(), window, cx);
            },
        );
        let followed = cx.observe(&link, |_, _, cx| cx.notify());
        // The song playing is marked on the page.
        let heard = cx.observe(&player, |_, _, cx| cx.notify());
        let noticed = cx.observe(&notices, |_, _, cx| cx.notify());
        // The tab's badge says what they ask for.
        let badged = cx.observe(&devices, |_, _, cx| cx.notify());
        let nav_reset =
            cx.subscribe(
                &nav,
                |shell: &mut Self, _, event: &NavigationEvent, cx| match event {
                    NavigationEvent::Reset => shell.reset_navigation(cx),
                },
            );
        let bar = cx.new(|cx| PlayerBar::new(link.clone(), player.clone(), places.clone(), cx));
        // The bar's cover, or its album's name, opens the album.
        let from_bar = cx.subscribe_in(
            &bar,
            window,
            |shell: &mut Self, _, event: &crate::bar::BarEvent, window, cx| match event {
                crate::bar::BarEvent::LeanBack => shell.toggle_lean(window, cx),
                crate::bar::BarEvent::OpenAlbum(row) => {
                    // Already open, it opens nothing.
                    let open = shell
                        .album_page()
                        .is_some_and(|album| album.read(cx).row.id == row.id);
                    if !open {
                        shell.open_album(Arc::clone(row), None, None, window, cx);
                    }
                }
            },
        );
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        ritornel_ui::restore_focus_on_loss(window, cx);
        // Search gives the keys back to the shell, whose keys are the
        // window's shortcuts.
        let search = cx.new(|cx| SearchBox::new(link.clone(), focus.clone(), window, cx));
        let from_search = cx.subscribe_in(&search, window, Self::on_search);
        let history = cx.new(|cx| HistoryPage::new_dormant(&link, cx).with_home(focus.clone()));
        let from_history = cx.subscribe_in(&history, window, Self::on_history);
        // Restore parked navigation state from a previously closed main window
        // in this app run, rebinding page event subscriptions and focus handles.
        let mut tints = Vec::new();
        let (pages, library, collections, history_visit) = match nav.update(cx, |nav, _| nav.take())
        {
            Some(mut saved) => {
                let fallback = saved.library.clone();
                saved.pages.prune(
                    |page| !page.is_gone(cx),
                    || Page::Library {
                        visit: fallback,
                        detour: false,
                    },
                );
                for page in saved.pages.iter_mut() {
                    match page {
                        Page::Album { album, events } => {
                            *events = Some(cx.subscribe_in(album, window, Self::on_album));
                        }
                        Page::Artist { artist, events, .. } => {
                            *events = Some(cx.subscribe_in(artist, window, Self::on_artist));
                        }
                        Page::Devices(page) => {
                            page.update(cx, |page, _| page.set_home(focus.clone()));
                        }
                        Page::Library { .. } | Page::History(_) | Page::NotBuilt(_) => {}
                    }
                }
                if let Page::Library { visit, .. } = saved.pages.current() {
                    wall.update(cx, |wall, cx| wall.restore(visit, cx));
                } else if let Page::History(visit) = saved.pages.current() {
                    history.update(cx, |history, cx| history.restore(visit, cx));
                }
                let current = Shown::of(saved.pages.current(), &history);
                current.seen(true, cx);
                if current.bannered()
                    && let Some((key, image)) = current.wash(cx)
                {
                    let now = Instant::now();
                    let since = now
                        .checked_sub(std::time::Duration::from_secs(1))
                        .unwrap_or(now);
                    tints.push(Tint { key, image, since });
                }
                (
                    saved.pages,
                    saved.library,
                    saved.collections,
                    saved.history_visit,
                )
            }
            None => {
                let library = wall.update(cx, |wall, _| wall.visit());
                let pages = History::new(Page::Library {
                    visit: library.clone(),
                    detour: false,
                });
                (pages, library, Default::default(), HistoryVisit::default())
            }
        };
        // The menus' items open pages through the shell.
        let initially_ready = wall.read(cx).listed();
        let connected = matches!(link.read(cx).state, crate::link::State::Connected(_));
        let initial_collection = wall.read(cx).kind.name();
        let here = cx.entity().downgrade();
        cx.set_global(crate::menu::Here(here));
        cx.set_global(crate::menu::AppLink(link.clone()));
        crate::platform::main_window(window);
        let on_wall = matches!(pages.current(), Page::Library { .. });
        wall.update(cx, |wall, cx| wall.seen(on_wall, cx));
        let subject = pages.current().subject(cx);
        link.update(cx, |link, cx| link.focus(subject, cx));
        Self {
            link,
            wall,
            history,
            player,
            notices,
            artwork,
            places,
            devices,
            nav,
            bar,
            search,
            pages,
            library,
            collections,
            history_visit,
            _choice: choice,
            _song: song,
            _history: from_history,
            launch: crate::launch::Stage::new(initially_ready, connected, initial_collection),
            connection_hovered: false,
            connection_bounds: Rc::default(),
            window_id: window.window_handle().window_id(),
            arrival: Arrival::settled(),
            leaving: None,
            tints,
            ebbing: None,
            carry: None,
            card: None,
            move_frames: Vec::new(),
            lean: None,
            width: 0.,
            height: 0.,
            left_devices: None,
            focus,
            _open: open,
            _wall_ready: wall_ready,
            _to_artist: to_artist,
            _from_bar: from_bar,
            _search: from_search,
            _link: followed,
            _player: heard,
            _notices: noticed,
            _devices: badged,
            _nav: nav_reset,
            #[cfg(test)]
            renders: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn launch_scene(&self) -> &crate::launch::Scene {
        self.launch.last_scene()
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn hold_launch(
        &mut self,
        hold: Option<crate::launch::Hold>,
        cx: &mut Context<Self>,
    ) {
        self.launch.hold(hold);
        cx.notify();
    }

    /// Cleans up window-local state and parks navigation when the main window
    /// closes (`MainWindow::on_release`).
    fn close_window(&mut self, cx: &mut gpui::App) {
        self.artwork.update(cx, |artwork, _| artwork.close_window());
        ritornel_ui::OverlayHost::dismiss_in(self.window_id, cx);
        self.release_carry(cx);
        self.tints.clear();
        // Reset window-local panel state so a reopened window starts fresh
        // while Player and Places stay alive for the Dock and menu bar.
        self.player
            .update(cx, |player, cx| player.toggle_card(Some(false), cx));
        self.places.update(cx, |places, cx| places.close_picker(cx));
        frost::clear(cx);
        crate::carry::clear(cx);
        crate::platform::forget_main_window();
        if !self.link.read(cx).quitting.get() {
            self.park_navigation(cx);
        }
    }

    pub(crate) fn host_scrub(&mut self, slot: ScrubSlot, cx: &mut gpui::App) -> Entity<ScrubBar> {
        self.bar.update(cx, |bar, _| bar.host_scrub(slot))
    }

    pub(crate) fn bar_covered(&self) -> bool {
        self.lean.is_some() || self.carry.is_some()
    }

    fn root_focus(&self, cx: &gpui::App) -> FocusHandle {
        self.lean
            .as_ref()
            .map_or_else(|| self.focus.clone(), |(l, _)| l.read(cx).focus.clone())
    }

    pub(crate) fn in_text_field(&self, window: &Window, cx: &gpui::App) -> bool {
        self.search.read(cx).focused(window, cx)
            || (matches!(self.pages.current(), Page::Library { .. })
                && self.wall.read(cx).filter_typing(window, cx))
            || (matches!(self.pages.current(), Page::History(_))
                && self.history.read(cx).typing(window, cx))
            || matches!(self.pages.current(), Page::Album { album, .. }
                if album.read(cx).identify_typing(window, cx))
            || matches!(self.pages.current(), Page::Devices(d) if d.read(cx).typing(window, cx))
    }

    fn window_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scope = self
            .lean
            .as_ref()
            .map(|(l, _)| l.read(cx).focus.clone())
            .or_else(|| ritornel_ui::OverlayHost::focus_scope(window, cx));
        if ritornel_ui::handle_tab_navigation(event, scope.as_ref(), window, cx) {
            cx.stop_propagation();
            return;
        }
        // Typing in Search or a Devices field belongs to the field; an
        // unconsumed Escape leaves the field and returns focus to root.
        if self.in_text_field(window, cx) {
            if !event.keystroke.modifiers.modified() && event.keystroke.key == "escape" {
                window.focus(&self.root_focus(cx), cx);
                cx.stop_propagation();
            }
            return;
        }
        // ⌥↑ and ⌥↓ while a volume slider is shown.
        if self
            .places
            .update(cx, |places, cx| places.volume_key(&event.keystroke, cx))
        {
            cx.stop_propagation();
            return;
        }
        let keys = &event.keystroke;
        let mods = keys.modifiers;
        if mods == crate::platform::KEYS.skip {
            let dir = match keys.key.as_str() {
                "left" => Some(SkipDirection::Previous),
                "right" => Some(SkipDirection::Next),
                _ => None,
            };
            if let Some(dir) = dir {
                self.player.update(cx, |p, cx| p.skip(dir, cx));
                cx.stop_propagation();
                return;
            }
        }
        let bare = !mods.platform && !mods.control && !mods.function;
        // With Lean back open there is no wall: Esc puts it away, and ←/→ turn its facts.
        if let Some((lean, _)) = &self.lean {
            if keys.key == "escape" && bare && !mods.alt && !mods.shift {
                lean.update(cx, |lean, cx| lean.close(cx));
                cx.stop_propagation();
                return;
            }
            if bare && !mods.alt {
                let by = match keys.key.as_str() {
                    "left" => Some(-1),
                    "right" => Some(1),
                    _ => None,
                };
                if let Some(by) = by {
                    lean.update(cx, |lean, cx| lean.key_step(by, cx));
                    cx.stop_propagation();
                    return;
                }
            }
        }
        let root = self.root_focus(cx);
        let at_root = window.focused(cx).is_none_or(|f| f == root);
        if self.lean.is_none() {
            let scroll = |s: &Entity<ritornel_ui::ScrollState>, cx: &mut Context<Self>| {
                s.update(cx, |s, cx| s.scroll_key(keys, cx))
            };
            let handled = match self.pages.current() {
                Page::Devices(d) => d.update(cx, |d, cx| d.key(keys, cx)),
                Page::Library { .. } if at_root => {
                    self.wall.update(cx, |w, cx| w.key(event, window, cx))
                }
                Page::Album { album, .. } if at_root => scroll(&album.read(cx).scroll.clone(), cx),
                Page::Artist { artist, .. } if at_root => {
                    scroll(&artist.read(cx).scroll.clone(), cx)
                }
                Page::History(_) if at_root => {
                    self.history.update(cx, |history, cx| history.key(keys, cx))
                }
                _ => false,
            };
            if handled {
                cx.stop_propagation();
                return;
            }
        }
        // Esc puts Library filters or Up next away, or returns focus to root.
        if keys.key == "escape" && bare && !mods.alt && !mods.shift {
            let closed = (self.lean.is_none()
                && matches!(self.pages.current(), Page::Library { .. })
                && self.wall.update(cx, |w, cx| w.close_filters(cx)))
                || (self.lean.is_none()
                    && matches!(self.pages.current(), Page::History(_))
                    && self
                        .history
                        .update(cx, |history, cx| history.close_finder(window, cx)))
                || (self.player.read(cx).open && {
                    self.toggle_card(Some(false), cx);
                    true
                });
            if closed {
                cx.stop_propagation();
                return;
            }
            if window.focused(cx).is_some_and(|f| f != root) {
                window.focus(&root, cx);
                cx.stop_propagation();
            }
            return;
        }
        if keys.key == "space" && at_root && bare && !mods.alt && !mods.shift {
            self.player.update(cx, Player::toggle);
            cx.stop_propagation();
        }
    }

    fn clear_button_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.root_focus(cx);
        if window.focused(cx).is_some_and(|f| f != root)
            && crate::drawn::layer(window, cx).is_none()
            && !ritornel_ui::OverlayHost::owns_focus(window, cx)
            && !self.in_text_field(window, cx)
        {
            window.focus(&root, cx);
        }
    }

    /// Opens Lean back while something is playing, or closes it.
    pub(crate) fn toggle_lean(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        ritornel_ui::OverlayHost::dismiss(window, cx);
        if let Some((lean, _)) = &self.lean {
            if !lean.read(cx).leaving() {
                lean.update(cx, |lean, cx| lean.close(cx));
            }
            return;
        }
        if !self.player.read(cx).on() {
            return;
        }
        self.search.update(cx, |s, cx| s.close(window, cx));
        let lean =
            cx.new(|cx| crate::lean::LeanBack::new(self.link.clone(), self.player.clone(), cx));
        let lean_focus = lean.read(cx).focus.clone();
        // Move keyboard focus into the Lean back dialog root and mark it active
        // so Tab and AccessKit cannot reach background controls behind the modal.
        window.focus(&lean_focus, cx);
        ritornel_ui::set_modal(Some(lean_focus.clone()), window, cx);
        // Defer so `drawn::dismiss` runs outside this window update; `lean_focus`
        // already holds focus so closing any open popup won't restore old focus.
        cx.defer(crate::drawn::dismiss);
        let focus_guard = cx.on_focus_out(&lean_focus, window, |s, _, w, cx| s.confine_lean(w, cx));
        let active_guard = cx.observe_window_activation(window, |s, w, cx| s.confine_lean(w, cx));
        let win = window.window_handle();
        let modal_target = lean_focus.clone();
        let key_guard = cx.intercept_keystrokes(move |_, window, cx| {
            if window.window_handle() == win && !modal_target.contains_focused(window, cx) {
                window.focus(&modal_target, cx);
                window.prevent_default();
                cx.stop_propagation();
            }
        });
        let heard =
            cx.subscribe_in(
                &lean,
                window,
                |shell: &mut Self, _, event, window, cx| match event {
                    crate::lean::LeanEvent::BarCover(away) => {
                        let away = *away;
                        shell.bar.update(cx, |bar, cx| {
                            bar.cover_away = away;
                            cx.notify();
                        });
                    }
                    crate::lean::LeanEvent::Gone => shell.clear_lean(window, cx),
                },
            );
        self.lean = Some((lean, [heard, focus_guard, active_guard, key_guard]));
        cx.notify();
    }

    /// Snaps stray focus back into Lean back while it is open.
    fn confine_lean(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((lean, _)) = &self.lean {
            let target = lean.read(cx).focus.clone();
            if !target.contains_focused(window, cx) {
                window.focus(&target, cx);
            }
        }
    }

    /// Removes Lean back immediately, clearing its modal scope and bar cover lock.
    fn clear_lean(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.lean.take().is_none() {
            return;
        }
        ritornel_ui::set_modal(None, window, cx);
        self.bar.update(cx, |bar, cx| {
            bar.cover_away = false;
            cx.notify();
        });
        cx.notify();
    }

    /// Starts Lean back on its way out, when it is open. Whether it was.
    fn close_lean(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((lean, _)) = &self.lean else {
            return false;
        };
        lean.update(cx, |lean, cx| lean.close(cx));
        true
    }

    /// The artist whose page is open, if one is.
    pub(crate) fn artist_here(&self, cx: &gpui::App) -> Option<Id> {
        match self.pages.current() {
            Page::Artist { artist, .. } => Some(artist.read(cx).artist_id),
            _ => None,
        }
    }

    /// The session with the server, while there is one.
    pub(crate) fn net(&self, cx: &gpui::App) -> Option<Arc<crate::net::Net>> {
        self.link.read(cx).net()
    }

    pub(crate) fn album_page(&self) -> Option<Entity<Album>> {
        match self.pages.current() {
            Page::Album { album, .. } => Some(album.clone()),
            _ => None,
        }
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn devices_page(&self) -> Option<Entity<DevicesPage>> {
        match self.pages.current() {
            Page::Devices(devices) => Some(devices.clone()),
            _ => None,
        }
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn artist_page(&self) -> Option<Entity<Artist>> {
        match self.pages.current() {
            Page::Artist { artist, .. } => Some(artist.clone()),
            _ => None,
        }
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn history_page(&self) -> Option<Entity<HistoryPage>> {
        matches!(self.pages.current(), Page::History(_)).then(|| self.history.clone())
    }

    /// Whether Up next's card is open and moves the page over: with room
    /// for it, at 1180 points wide or more.
    fn pushed(&self, cx: &gpui::App) -> bool {
        self.player.read(cx).open && self.width >= upnext::ROOM_FOR_CARD
    }

    /// Holds the pointer on the title bar's connection, or lets it go.
    pub(crate) fn hover_connection(&mut self, over: bool, cx: &mut Context<Self>) {
        self.connection_hovered = over;
        cx.notify();
    }

    /// Opens or closes Up next's card, as ⌥⌘U and the player bar's button do.
    pub(crate) fn toggle_card(&mut self, open: Option<bool>, cx: &mut Context<Self>) {
        self.player
            .update(cx, |player, cx| player.toggle_card(open, cx));
    }

    /// Tells the hub whose page is on screen.
    fn focus_page(&self, cx: &mut gpui::App) {
        let on_wall = matches!(self.pages.current(), Page::Library { .. });
        self.wall.update(cx, |wall, cx| wall.seen(on_wall, cx));
        let subject = self.pages.current().subject(cx);
        self.link.update(cx, |link, cx| link.focus(subject, cx));
    }

    /// The page open now, as drawn.
    fn shown(&self) -> Shown {
        Shown::of(self.pages.current(), &self.history)
    }

    fn dismiss_chrome(&mut self, cx: &mut Context<Self>) {
        ritornel_ui::OverlayHost::dismiss_in(self.window_id, cx);
        // Lying over the page, Up next's card closes when you go somewhere.
        if self.player.read(cx).open && !self.pushed(cx) {
            self.toggle_card(Some(false), cx);
        }
    }

    /// A page has replaced `left`: it fades out before the next arrives,
    /// which waits to be ready; between an artist and an album, at their
    /// tops, the headings share a position.
    fn moved(&mut self, left: Shown, left_top: f32, cx: &mut Context<Self>) {
        self.dismiss_chrome(cx);
        self.move_frames = vec![Instant::now()];
        let still = crate::platform::reduce_motion();
        let now = self.shown();
        left.seen(false, cx);
        now.seen(true, cx);
        self.focus_page(cx);
        if let Shown::Devices(devices) = &left {
            self.left_devices = Some(devices.clone());
        }
        for page in self.pages.distant().map(|p| Shown::of(p, &self.history)) {
            match page {
                Shown::Album(album) => album.update(cx, |album, cx| album.trim_behind(cx)),
                Shown::Artist(artist) => artist.update(cx, |artist, cx| artist.trim_behind(cx)),
                _ => {}
            }
        }
        let hold = left.bannered() && now.bannered() && left_top < 8. && now.top(cx) < 8. && !still;
        let entrance = matches!(now, Shown::Artist(_)) && !hold;
        let same_surface = matches!(
            (&left, &now),
            (Shown::Wall, Shown::Wall) | (Shown::History(_), Shown::History(_))
        );
        let arrival = Arrival::new(hold, entrance, still || same_surface);
        let opacity = self.arrival.at(arrival.started).0;
        // Two visits draw through the same wall or History entity. Never render it twice.
        self.leaving = (!still && !same_surface && opacity > 0.).then_some((left, opacity));
        self.arrival = arrival;
        // Leaving a page that borrowed its colour for one that has none,
        // the colour ebbs away as the page leaves.
        if !now.bannered() && !self.tints.is_empty() && self.ebbing.is_none() {
            self.ebbing = Some(Instant::now());
        }
        self.traced("now on", cx);
        cx.notify();
    }

    fn chosen(
        &mut self,
        wall: &Entity<Wall>,
        choice: &Choice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if wall.read(cx).is_stale() {
            return;
        }
        let Page::Library { visit, detour } = self.pages.current_mut() else {
            return;
        };
        if !matches!(choice, Choice::Filter(Some(_))) {
            window.focus(&self.focus, cx);
        }
        let Choice::Collection(kind) = choice else {
            if matches!(choice, Choice::Focus) {
                return;
            }
            *visit = wall.update(cx, |wall, cx| {
                wall.edit(choice, cx);
                wall.visit()
            });
            if !*detour {
                self.library = visit.clone();
                if matches!(choice, Choice::Order(_) | Choice::Display(_)) {
                    wall.read(cx).remember();
                }
            }
            return;
        };
        if !*detour && visit.kind == *kind {
            return;
        }
        self.finish_carry(cx);
        self.leave(cx);
        self.library = wall.update(cx, |wall, cx| {
            if let Some(saved) = self.collections.get(kind) {
                wall.restore(saved, cx);
            } else {
                wall.collection(*kind, cx);
            }
            wall.remember();
            wall.visit()
        });
        self.pages.go(Page::Library {
            visit: self.library.clone(),
            detour: false,
        });
        self.moved(Shown::Wall, 0., cx);
    }

    fn save_library_visit(&mut self, cx: &mut gpui::App) {
        match self.pages.current_mut() {
            Page::Library { visit, detour } => {
                *visit = self.wall.update(cx, |wall, cx| wall.leave(cx));
                if !*detour {
                    self.collections.insert(visit.kind, visit.clone());
                    if self.library.same_view(visit) {
                        self.library = visit.clone();
                    }
                }
            }
            Page::History(visit) => {
                *visit = self.history.read(cx).visit(cx);
                self.history_visit = visit.clone();
            }
            _ => {}
        }
    }

    fn leave(&mut self, cx: &mut Context<Self>) -> Shown {
        self.save_library_visit(cx);
        self.shown()
    }

    /// Saves the current page, Back/Forward history, and Library visits into
    /// app-lifetime storage as the main window closes.
    fn park_navigation(&mut self, cx: &mut gpui::App) {
        self.save_library_visit(cx);
        Shown::of(self.pages.current(), &self.history).seen(false, cx);
        for page in self.pages.iter_mut() {
            page.detach_events();
        }
        let pages = std::mem::replace(&mut self.pages, History::new(Page::NotBuilt(Tab::Today)));
        self.focus_page(cx);
        let library = self.library.clone();
        let collections = std::mem::take(&mut self.collections);
        let history_visit = self.history_visit.clone();
        self.nav.update(cx, |nav, _| {
            nav.park(SavedNavigation {
                pages,
                library,
                collections,
                history_visit,
            });
        });
    }

    /// Drops navigation history from a previous hub or library while the
    /// window is open and returns cleanly to Library.
    fn reset_navigation(&mut self, cx: &mut Context<Self>) {
        self.dismiss_chrome(cx);
        self.release_carry(cx);
        Shown::of(self.pages.current(), &self.history).seen(false, cx);
        self.history.update(cx, |history, cx| history.reset(cx));
        self.leaving = None;
        self.tints.clear();
        self.ebbing = None;
        self.left_devices = None;
        self.collections.clear();
        self.history_visit = HistoryVisit::default();
        let holds = self.link.read(cx).net().is_some_and(|net| net.holds);
        let library = self.wall.update(cx, |wall, cx| {
            if holds {
                wall.collection(wall.kind, cx);
            }
            wall.visit()
        });
        self.library = library.clone();
        self.pages = History::new(Page::Library {
            visit: library,
            detour: false,
        });
        self.arrival = Arrival::settled();
        self.focus_page(cx);
        cx.notify();
    }

    /// Discards a removed album or artist page (when shown, stepping back to
    /// the previous valid visit or Library with a short notice; when behind or
    /// ahead, pruning it quietly).
    fn page_gone(&mut self, is_current: bool, notice: &'static str, cx: &mut Context<Self>) {
        if !is_current {
            self.pages.retain_other(|page| !page.is_gone(cx));
            cx.notify();
            return;
        }
        self.dismiss_chrome(cx);
        self.release_carry(cx);
        Shown::of(self.pages.current(), &self.history).seen(false, cx);
        self.leaving = None;
        let fallback = self.library.clone();
        self.pages.prune(
            |page| !page.is_gone(cx),
            || Page::Library {
                visit: fallback,
                detour: false,
            },
        );
        self.restore_wall(cx);
        let now = self.shown();
        now.seen(true, cx);
        self.focus_page(cx);
        if !now.bannered() && !self.tints.is_empty() && self.ebbing.is_none() {
            self.ebbing = Some(Instant::now());
        }
        self.arrival = Arrival::settled();
        self.notices
            .update(cx, |notices, cx| notices.say(notice, cx));
        cx.notify();
    }

    fn restore_wall(&mut self, cx: &mut Context<Self>) {
        match self.pages.current() {
            Page::Library { visit, .. } => {
                self.wall.update(cx, |wall, cx| wall.restore(visit, cx));
            }
            Page::History(visit) => {
                self.history_visit = visit.clone();
                self.history
                    .update(cx, |history, cx| history.restore(visit, cx));
            }
            _ => {}
        }
    }

    fn on_history(
        &mut self,
        _history: &Entity<HistoryPage>,
        event: &HistoryEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            HistoryEvent::Sync(updated) => {
                if let Page::History(visit) = self.pages.current_mut() {
                    *visit = updated.clone();
                }
                self.history_visit = updated.clone();
                cx.notify();
            }
            HistoryEvent::Visit { next, prev } => {
                if let Page::History(visit) = self.pages.current_mut() {
                    if visit.what == next.what && visit.when == next.when {
                        return;
                    }
                    *visit = prev.clone();
                }
                self.history_visit = next.clone();
                self.finish_carry(cx);
                let left = self.shown();
                self.pages.go(Page::History(next.clone()));
                self.moved(left, prev.top, cx);
            }
            HistoryEvent::Notice(msg) => {
                self.notices.update(cx, |notices, cx| notices.say(*msg, cx));
            }
        }
    }

    fn is_on_tab(&self, tab: Tab, cx: &gpui::App) -> bool {
        match (tab, self.pages.current()) {
            (Tab::Library, Page::Library { detour: false, .. })
            | (Tab::Devices, Page::Devices(_)) => true,
            (Tab::History, Page::History(_)) => self.history.read(cx).visit(cx).is_start(),
            (_, Page::NotBuilt(open)) => *open == tab,
            _ => false,
        }
    }

    /// Goes to a tab, as clicking it does. Returning to History restores the
    /// last History visit; clicking History again while already on History
    /// returns to All time at the top as a normal Back-able navigation.
    pub(crate) fn go(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if self.is_on_tab(tab, cx) {
            return;
        }
        let page = match tab {
            Tab::Library => Page::Library {
                visit: self.library.clone(),
                detour: false,
            },
            Tab::History => {
                let visit = if matches!(self.pages.current(), Page::History(_)) {
                    HistoryVisit {
                        lens: self
                            .history
                            .read(cx)
                            .lens
                            .clamp_for(crate::history::HistoryWhen::AllTime),
                        ..HistoryVisit::default()
                    }
                } else {
                    self.history_visit.clone()
                };
                Page::History(visit)
            }
            Tab::Devices => {
                let devices = self.devices.clone();
                let home = self.focus.clone();
                Page::Devices(cx.new(|cx| DevicesPage::new(devices, home, cx)))
            }
            _ => Page::NotBuilt(tab),
        };
        self.finish_carry(cx);
        let left = self.leave(cx);
        let left_top = left.top(cx);
        let carried = self.carry_cover_from(&left, cx);
        self.pages.go(page);
        self.restore_wall(cx);
        self.aim_carried(carried, &left, cx);
        self.moved(left, left_top, cx);
    }

    fn on_open(
        &mut self,
        _wall: &Entity<Wall>,
        event: &OpenAlbum,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open(Arc::clone(&event.row), event.art, window, cx);
    }

    pub(crate) fn open(
        &mut self,
        row: Arc<TileRow>,
        from: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.pages.current(), Page::Library { .. }) {
            return;
        }
        let small = row
            .art
            .and_then(|art| self.wall.read(cx).covers.image(art))
            .or_else(|| row.no_cover.as_deref().map(theme::soft_cached));
        let ground = row
            .art
            .and_then(|art| self.wall.read(cx).covers.colors.get(&art).copied())
            .map_or(row.soft, theme::ground);
        let takeoff = Takeoff {
            came: Came::Wall,
            from,
            ground,
        };
        self.open_album(row, small, Some(takeoff), window, cx);
    }

    /// Opens a record's page from wherever it was asked for. With a
    /// take-off, from the wall or a record on another page, its cover
    /// travels to the page; without one, a cover on the page left travels
    /// to it, if it has a place there.
    pub(crate) fn open_album(
        &mut self,
        row: Arc<TileRow>,
        small: Option<Arc<RenderImage>>,
        flight: Option<Takeoff>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(net) = self.link.read(cx).net() else {
            return;
        };
        let album_ref = match row.destination() {
            Subject::Song(_) => return,
            crate::wall::Subject::Album(album) => album,
            crate::wall::Subject::Artist(artist) => {
                // An artist with no picture, only their initial, has nothing
                // to carry: their tile stays as it is.
                let flight = flight.filter(|_| row.art.is_some());
                self.open_artist_from(artist, row.title.clone(), small, flight, window, cx);
                return;
            }
        };
        self.finish_carry(cx);
        let still = crate::platform::reduce_motion();
        let player = self.player.clone();
        let link = self.link.clone();
        let album = cx.new(|cx| {
            Album::new(
                net,
                &link,
                player,
                album_ref,
                Arc::clone(&row),
                small.clone(),
                window,
                cx,
            )
        });
        let events = cx.subscribe_in(&album, window, Self::on_album);
        let left = self.leave(cx);
        let left_top = left.top(cx);
        let carried = if flight.is_none() {
            self.carry_cover_from(&left, cx)
        } else {
            None
        };
        if let Some(takeoff) = flight.filter(|_| !still) {
            // The cover clicked is hidden where it was, and its place
            // on the page, until it lands.
            let mut hidden = vec![Hidden::Album(album.clone())];
            match &takeoff.came {
                Came::Wall => {
                    self.wall
                        .update(cx, |wall, _| wall.away = Some(row.subject));
                    hidden.push(Hidden::Wall);
                }
                Came::Page(landings) => {
                    landings.away.set(Some(row.id));
                    hidden.push(Hidden::Landing(Rc::clone(landings)));
                }
            }
            album.update(cx, |album, _| album.cover_away = true);
            self.carry = Some(Carry {
                image: small.clone(),
                ground: takeoff.ground,
                from: takeoff.from,
                radius: (10., 12.),
                round: (false, false),
                shadow: (0., 1.),
                to_image: None,
                target: Target::Album(album.clone()),
                phase: Phase::Waiting,
                back: false,
                hidden,
                started: Instant::now(),
                frames: Vec::new(),
            });
        }
        self.pages.go(Page::Album {
            album,
            events: Some(events),
        });
        self.aim_carried(carried, &left, cx);
        self.moved(left, left_top, cx);
    }

    fn open_release(
        &mut self,
        kind: ritornel_contract::RecordType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.finish_carry(cx);
        let left = self.leave(cx);
        let top = left.top(cx);
        let visit = self.wall.update(cx, |wall, cx| wall.by_release(kind, cx));
        self.pages.go(Page::Library {
            visit,
            detour: true,
        });
        self.moved(left, top, cx);
    }

    fn on_album(
        &mut self,
        album: &Entity<Album>,
        event: &AlbumEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AlbumEvent::Release(kind) => {
                self.open_release(*kind, window, cx);
            }
            AlbumEvent::Open(row, lift) => self.open_lifted(row, lift.as_ref(), window, cx),
            AlbumEvent::Artist(artist, name) => {
                self.up_to_artist(*artist, name.clone(), window, cx)
            }
            AlbumEvent::Gone => {
                let current = self.album_page().is_some_and(|open| open == *album);
                self.page_gone(current, "That record is no longer in the library", cx);
            }
        }
    }

    /// What a search chose: an artist's page, a record's with its cover
    /// lifted from the list, a song's album with the song marked, or a
    /// song on no record, played.
    fn on_search(
        &mut self,
        _search: &Entity<SearchBox>,
        event: &SearchEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SearchEvent::OpenArtist(artist, name) => {
                self.open_artist(*artist, name.clone(), window, cx);
            }
            SearchEvent::OpenAlbum { row, lift, mark } => {
                let (small, takeoff) = match lift {
                    Some((from, image)) => (
                        image.clone(),
                        Some(Takeoff {
                            came: Came::Page(Rc::default()),
                            from: *from,
                            ground: row.soft,
                        }),
                    ),
                    None => (None, None),
                };
                self.open_album(Arc::clone(row), small, takeoff, window, cx);
                if let Some(song) = mark
                    && let Some(album) = self.album_page()
                {
                    album.update(cx, |album, cx| album.mark(*song, cx));
                }
            }
            SearchEvent::Play(song) => {
                let source = ritornel_contract::PlaySource::Tracks {
                    track_ids: vec![(*song).into()],
                };
                let context = Some(ritornel_contract::PlayContext::of(
                    ritornel_contract::ContextKind::Manual,
                    None,
                ));
                self.player
                    .update(cx, |player, cx| {
                        player.play(source, None, context, false, cx)
                    })
                    .detach();
            }
        }
    }

    /// Opens a record's page from a record on a page, its cover lifted
    /// from there when it was shown.
    fn open_lifted(
        &mut self,
        row: &Arc<TileRow>,
        lift: Option<&Lift>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let small = lift.and_then(|lift| lift.image.clone());
        let takeoff = lift.map(|lift| Takeoff {
            came: Came::Page(Rc::clone(&lift.landings)),
            from: lift.from,
            ground: row.soft,
        });
        self.open_album(Arc::clone(row), small, takeoff, window, cx);
    }

    pub(crate) fn open_artist(
        &mut self,
        artist: Id,
        name: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_artist_from(artist, name, None, None, window, cx);
    }

    /// Opens an artist's page. With a take-off from their tile on the wall,
    /// their picture travels from its circle to their portrait in the
    /// banner, the portrait coming in over the circle on the way; with no
    /// portrait to land on, it fades where it stands.
    fn open_artist_from(
        &mut self,
        artist: Id,
        name: SharedString,
        small: Option<Arc<RenderImage>>,
        takeoff: Option<Takeoff>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(net) = self.link.read(cx).net() else {
            return;
        };
        self.finish_carry(cx);
        let player = self.player.clone();
        let link = self.link.clone();
        let page = cx.new(|cx| Artist::new(net, &link, player, artist, name, cx));
        let events = cx.subscribe_in(&page, window, Self::on_artist);
        let left = self.leave(cx);
        let left_top = left.top(cx);
        let carried = self.carry_cover_from(&left, cx);
        let from_wall = matches!(
            &takeoff,
            Some(Takeoff {
                came: Came::Wall,
                ..
            })
        );
        let flies = match takeoff {
            Some(Takeoff {
                came: Came::Wall,
                from,
                ground,
            }) if !crate::platform::reduce_motion() => {
                self.wall
                    .update(cx, |wall, _| wall.away = Some(Subject::Artist(artist)));
                page.update(cx, |page, _| page.portrait_away = true);
                self.carry = Some(Carry {
                    image: small,
                    ground,
                    from,
                    radius: (0., 0.),
                    round: (true, false),
                    shadow: (0., 0.),
                    to_image: None,
                    target: Target::Portrait(page.clone()),
                    phase: Phase::Waiting,
                    back: false,
                    hidden: vec![Hidden::Wall, Hidden::Portrait(page.clone())],
                    started: Instant::now(),
                    frames: Vec::new(),
                });
                true
            }
            _ => false,
        };
        self.pages.go(Page::Artist {
            artist: page,
            from_wall,
            events: Some(events),
        });
        if !flies {
            self.aim_carried(carried, &left, cx);
        }
        self.moved(left, left_top, cx);
    }

    /// Where an artist's portrait stands in their banner, the page scrolled
    /// `top` points, in a window `width` points across.
    fn portrait_bounds(width: f32, top: f32) -> Bounds<Pixels> {
        let wide = crate::banner::portrait_wide(width);
        Bounds::new(
            gpui::point(
                px(width - wide),
                px(TITLE_BAR - top.min(crate::banner::SLIDE)),
            ),
            gpui::size(px(wide), px(crate::banner::HEIGHT)),
        )
    }

    /// Back to the wall from an artist's page, their portrait travels to
    /// their circle on the wall, the circle coming in over it on the way:
    /// when the portrait is shown, the banner whole, and their tile read.
    fn carry_portrait_home(
        &mut self,
        left: &Shown,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Shown::Artist(page) = left else {
            return false;
        };
        if crate::platform::reduce_motion() {
            return false;
        }
        let (artist, top, portrait) = {
            let page = page.read(cx);
            (page.artist_id, page.scroll.read(cx).top(), page.portrait())
        };
        let Some(portrait) = portrait.filter(|_| top < 8.) else {
            return false;
        };
        // Only to a tile that can be seen where the wall was left.
        let bottom = f32::from(window.viewport_size().height) - PLAYER_BAR;
        let found = self.wall.update(cx, |wall, _| {
            let index = wall.index_of(Subject::Artist(artist))?;
            let tile = wall.art_bounds(index)?;
            if !moves::seen(tile, TITLE_BAR + wall.strip(), bottom) {
                return None;
            }
            let row = wall.row(index)?;
            let image = row.art.and_then(|art| wall.covers.image(art));
            let ground = row
                .art
                .and_then(|art| wall.covers.colors.get(&art).copied())
                .map_or(row.soft, theme::ground);
            wall.away = Some(Subject::Artist(artist));
            Some((image, ground))
        });
        let Some((image, ground)) = found else {
            return false;
        };
        page.update(cx, |page, _| page.portrait_away = true);
        self.carry = Some(Carry {
            image: Some(portrait),
            ground,
            from: Self::portrait_bounds(self.width, top),
            radius: (0., 0.),
            round: (false, true),
            shadow: (0., 0.),
            to_image: image,
            target: Target::Wall(Subject::Artist(artist)),
            phase: Phase::Waiting,
            back: true,
            hidden: vec![Hidden::Wall, Hidden::Portrait(page.clone())],
            started: Instant::now(),
            frames: Vec::new(),
        });
        true
    }

    /// Up to an artist from one of their records: back, when their page is
    /// the one before; otherwise their page (`stage.up`).
    fn up_to_artist(
        &mut self,
        artist: Id,
        name: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let came_from = matches!(
            self.pages.previous(),
            Some(Page::Artist { artist: page, .. }) if page.read(cx).artist_id == artist
        );
        if came_from {
            self.back(window, cx);
        } else {
            self.open_artist(artist, name, window, cx);
        }
    }

    fn on_artist(
        &mut self,
        artist: &Entity<Artist>,
        event: &ArtistEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ArtistEvent::Open(row, lift) => self.open_lifted(row, lift.as_ref(), window, cx),
            // Up always reveals the artist. Back can return to a filtered wall
            // that excludes an artist opened through Search.
            ArtistEvent::Up(artist) => {
                if matches!(
                    self.pages.previous(),
                    Some(Page::Library { visit, .. }) if visit.all_artists()
                ) {
                    self.back(window, cx);
                } else {
                    self.finish_carry(cx);
                    let left = self.leave(cx);
                    let left_top = left.top(cx);
                    let visit = self.wall.update(cx, |wall, cx| {
                        wall.reveal(*artist, cx);
                        wall.visit()
                    });
                    self.pages.go(Page::Library {
                        visit,
                        detour: true,
                    });
                    self.moved(left, left_top, cx);
                }
            }
            ArtistEvent::Gone => {
                let current = matches!(
                    self.pages.current(),
                    Page::Artist { artist: open, .. } if open == artist
                );
                self.page_gone(current, "That artist is no longer in the library", cx);
            }
        }
    }

    /// Leaving an album page by any way but a cover clicked, its cover
    /// travels whole to its place on the next page, or fades there if it has
    /// none (`#carryCover`). Not when it has scrolled up under the banner.
    fn carry_cover_from(&mut self, left: &Shown, cx: &mut Context<Self>) -> Option<Carry> {
        let Shown::Album(album) = left else {
            return None;
        };
        if crate::platform::reduce_motion() {
            return None;
        }
        let page = album.read(cx);
        let from = page.cover_bounds(self.width - upnext::rail(cx), self.height, cx);
        if f32::from(from.origin.y + from.size.height) <= TITLE_BAR + 60. {
            return None;
        }
        let carry = Carry {
            image: page.best_cover(),
            ground: page.row.soft,
            from,
            radius: (12., 10.),
            round: (false, false),
            shadow: (1., 0.),
            to_image: None,
            target: Target::Nowhere,
            phase: Phase::Waiting,
            back: true,
            hidden: vec![Hidden::Album(album.clone())],
            started: Instant::now(),
            frames: Vec::new(),
        };
        album.update(cx, |album, _| album.cover_away = true);
        Some(carry)
    }

    /// Where a cover carried from the album page left goes on the page now
    /// open: its tile on the wall, or its record on an artist's page or the
    /// page it came from.
    fn aim_carried(&mut self, carried: Option<Carry>, left: &Shown, cx: &mut Context<Self>) {
        let Some(mut carry) = carried else { return };
        let Shown::Album(album) = left else { return };
        let record = album.read(cx).row.id;
        carry.target = match self.pages.current() {
            Page::Library { .. } => {
                let subject = album.read(cx).row.subject;
                self.wall.update(cx, |wall, _| wall.away = Some(subject));
                carry.hidden.push(Hidden::Wall);
                Target::Wall(subject)
            }
            Page::Artist { artist, .. } => {
                let landings = Rc::clone(&artist.read(cx).landings);
                landings.away.set(Some(record));
                carry.hidden.push(Hidden::Landing(Rc::clone(&landings)));
                Target::Landing(landings, record)
            }
            Page::Album { album, .. } => {
                let landings = Rc::clone(&album.read(cx).landings);
                if landings.bounds(record).is_some() {
                    landings.away.set(Some(record));
                    carry.hidden.push(Hidden::Landing(Rc::clone(&landings)));
                    Target::Landing(landings, record)
                } else {
                    Target::Nowhere
                }
            }
            Page::History(_) | Page::Devices(_) | Page::NotBuilt(_) => Target::Nowhere,
        };
        self.carry = Some(carry);
    }

    /// Ends the cover's flight at once, and shows what it hid.
    fn release_carry(&mut self, cx: &mut gpui::App) -> bool {
        let Some(carry) = self.carry.take() else {
            return false;
        };
        let gaps: Vec<f32> = carry
            .frames
            .windows(2)
            .map(|pair| match pair {
                [a, b] => b.duration_since(*a).as_secs_f32() * 1000.,
                _ => 0.,
            })
            .collect();
        let worst = gaps.iter().copied().fold(0f32, f32::max);
        let to = match carry.phase {
            Phase::Flying { to, .. } | Phase::Holding { to } => Some(to),
            _ => None,
        };
        crate::debug(format_args!(
            "fly {}: {} frames, longest gap {worst:.1} ms, {:.0} ms in all, from ({:.0}, {:.0}) {:.0} {}",
            if carry.back { "back" } else { "out" },
            carry.frames.len(),
            carry.started.elapsed().as_secs_f32() * 1000.,
            f32::from(carry.from.origin.x),
            f32::from(carry.from.origin.y),
            f32::from(carry.from.size.width),
            to.map_or_else(
                || "faded where it stood".to_owned(),
                |to| format!(
                    "to ({:.0}, {:.0}) {:.0}",
                    f32::from(to.origin.x),
                    f32::from(to.origin.y),
                    f32::from(to.size.width)
                ),
            ),
        ));
        for hidden in carry.hidden {
            match hidden {
                Hidden::Wall => self.wall.update(cx, |wall, cx| {
                    wall.away = None;
                    cx.notify();
                }),
                Hidden::Landing(landings) => landings.away.set(None),
                Hidden::Album(album) => album.update(cx, |album, cx| {
                    album.cover_away = false;
                    cx.notify();
                }),
                Hidden::Portrait(artist) => artist.update(cx, |artist, cx| {
                    artist.portrait_away = false;
                    cx.notify();
                }),
            }
        }
        true
    }

    fn finish_carry(&mut self, cx: &mut Context<Self>) {
        if self.release_carry(cx) {
            cx.notify();
        }
    }

    /// The frames of a change of page, once it has settled: how many, the
    /// longest gap between two and when it came, and every gap over 12 ms.
    fn trace_move(&mut self) {
        let frames = std::mem::take(&mut self.move_frames);
        let (Some(first), Some(last)) = (frames.first(), frames.last()) else {
            return;
        };
        let gaps: Vec<(f32, f32)> = frames
            .windows(2)
            .filter_map(|pair| match pair {
                [a, b] => Some((moves::since(*first, *a), moves::since(*a, *b))),
                _ => None,
            })
            .collect();
        let worst = gaps.iter().copied().fold(
            (0., 0.),
            |worst, gap| if gap.1 > worst.1 { gap } else { worst },
        );
        let long: Vec<String> = gaps
            .iter()
            .filter(|(_, gap)| *gap > 12.)
            .map(|(at, gap)| format!("{gap:.0} at +{at:.0}"))
            .collect();
        crate::debug(format_args!(
            "move: {} frames in {:.0} ms, longest gap {:.1} ms at +{:.0} ms; over 12 ms: [{}]",
            frames.len(),
            moves::since(*first, *last),
            worst.1,
            worst.0,
            long.join(", ")
        ));
    }

    fn traced(&self, how: &str, cx: &gpui::App) {
        let page = match self.pages.current() {
            Page::Library { .. } => format!("the {} wall", self.wall.read(cx).kind.name()),
            Page::Album { album, .. } => format!("album “{}”", album.read(cx).row.title),
            Page::Artist { artist, .. } => format!("artist {}", artist.read(cx).artist_id),
            Page::History(visit) => visit.when.trace_label(),
            Page::Devices(_) => "Devices".to_owned(),
            Page::NotBuilt(tab) => format!("{} (not built)", tab.label()),
        };
        crate::debug(format_args!(
            "page: {how} {page}{}",
            if self.arrival.hold {
                ", the banner held"
            } else {
                ""
            }
        ));
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn open_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let found = self.wall.update(cx, |wall, _| {
            Some((wall.row(index)?, wall.art_bounds(index)?))
        });
        if let Some((row, art)) = found {
            self.open(row, art, window, cx);
        }
    }

    pub(crate) fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.travel(Previous, window, cx);
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.travel(Next, window, cx);
    }

    fn travel(
        &mut self,
        direction: NavigationDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.lean.is_some() {
            if direction == Previous {
                self.close_lean(cx);
            }
            return;
        }
        if !self.pages.can_move(direction) {
            return;
        }
        self.search
            .update(cx, |search, cx| search.close(window, cx));
        window.focus(&self.focus, cx);
        self.finish_carry(cx);
        let left = self.leave(cx);
        let left_top = left.top(cx);
        let carried = self.carry_cover_from(&left, cx);
        let portrait = matches!(
            self.pages.travel(direction),
            Some(Page::Artist {
                from_wall: true,
                ..
            })
        );
        self.restore_wall(cx);
        if direction == Previous
            && matches!(self.pages.current(), Page::Library { .. })
            && let Shown::Artist(artist) = &left
            && !(portrait && self.carry_portrait_home(&left, window, cx))
        {
            let artist = artist.read(cx).artist_id;
            self.wall.update(cx, |wall, cx| wall.settle(artist, cx));
        }
        self.aim_carried(carried, &left, cx);
        self.moved(left, left_top, cx);
    }

    fn tile_bounds(&self, subject: Subject, cx: &gpui::App) -> Option<Bounds<Pixels>> {
        let wall = self.wall.read(cx);
        wall.art_bounds(wall.index_of(subject)?)
    }

    /// The page is ready: a cover waiting for it is aimed at where its
    /// target rests now, before the page hops (`stage.ready`).
    fn aim(&mut self, width: f32, height: f32, now: Instant, cx: &mut Context<Self>) {
        let Some(carry) = &self.carry else { return };
        if !matches!(carry.phase, Phase::Waiting) {
            return;
        }
        let to = match &carry.target {
            Target::Album(album) => Some(album.read(cx).cover_bounds(
                width - upnext::rail(cx),
                height,
                cx,
            )),
            Target::Wall(subject) => self.tile_bounds(*subject, cx),
            Target::Landing(landings, record) => landings.bounds(*record),
            Target::Portrait(artist) => artist
                .read(cx)
                .expects_portrait()
                .then(|| Self::portrait_bounds(width, 0.)),
            Target::Nowhere => None,
        };
        let Some(carry) = &mut self.carry else { return };
        let top = match carry.target {
            Target::Wall(_) => TITLE_BAR + self.wall.read(cx).strip(),
            _ => TITLE_BAR,
        };
        carry.phase = match to.filter(|to| moves::seen(*to, top, height - PLAYER_BAR)) {
            Some(to) => {
                carry.radius.1 = match carry.target {
                    Target::Album(_) => 12.,
                    _ => 10.,
                };
                Phase::Flying { start: now, to }
            }
            None => Phase::Dropping { start: now },
        };
    }
}

/// CSS's `cubic-bezier(x1, y1, x2, y2)` at `t`.
pub(crate) fn bezier(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    let curve = |a: f32, b: f32, s: f32| {
        3. * a * s * (1. - s).powi(2) + 3. * b * s * s * (1. - s) + s.powi(3)
    };
    // Solve x(s) = t by bisection; it is monotonic.
    let (mut low, mut high) = (0f32, 1f32);
    for _ in 0..24 {
        let mid = (low + high) / 2.;
        if curve(x1, x2, mid) < t {
            low = mid;
        } else {
            high = mid;
        }
    }
    curve(y1, y2, (low + high) / 2.)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn wash_layer(image: Arc<RenderImage>, opacity: f32, width: f32, height: f32) -> AnyElement {
    // The picture a little larger than the window, so its edges are never seen.
    let side = width.max(height) + 180.;
    let (left, top) = ((width - side) / 2., (height - side) / 2.);
    // In the light palette the wash is a little lighter and fainter (0.8×).
    let opacity = if theme::dark() {
        opacity
    } else {
        opacity * 0.8
    };
    let window = gpui::Bounds::new(
        gpui::point(px(0.), px(0.)),
        gpui::size(px(width), px(height)),
    );
    frost::note(
        gpui::Bounds::new(
            gpui::point(px(left), px(top)),
            gpui::size(px(side), px(side)),
        ),
        window,
        frost::Fill::Picture(Arc::clone(&image)),
        opacity,
    );
    img(image)
        .absolute()
        .left(px(left))
        .top(px(top))
        .size(px(side))
        .object_fit(ObjectFit::Cover)
        .opacity(opacity)
        .into_any_element()
}

/// The wash's own blur, `blur(64px)`, as a Gaussian's deviation in points.
const WASH_SIGMA: f32 = 64.;
/// The bands the fade at each edge is drawn in, and how far each reaches.
const FADE_BANDS: usize = 6;
const FADE_BAND: f32 = 32.;

/// How much of a bounded Gaussian blur is missing `d` points in from the
/// window's edge: half the wash at the edge itself, nearly all of it three
/// deviations in. Because the wash image is blurred with its edges carried
/// outward, the fade is laid over it in the window's colour to reproduce
/// the edge falloff.
fn missing(d: f32) -> f32 {
    // 1 − Φ(d/σ), by Abramowitz and Stegun's 7.1.26 for erf.
    let x = d / (WASH_SIGMA * std::f32::consts::SQRT_2);
    let t = 1. / (1. + 0.327_591_1 * x);
    let poly = t
        * (0.254_829_6
            + t * (-0.284_496_74 + t * (1.421_413_7 + t * (-1.453_152 + t * 1.061_405_4))));
    let erf = 1. - poly * (-x * x).exp();
    0.5 * (1. - erf)
}

/// Snaps a logical coordinate to an integer device pixel using GPUI's
/// half-toward-zero rule so shared band boundaries round identically on both
/// sides of a seam.
fn snap_dp(logical: f32, scale: f32) -> f32 {
    let value = logical * scale;
    (value.abs() - 0.5).ceil().copysign(value)
}

/// Logical origin and extent for a band running between two snapped
/// device-pixel cutoffs `start_dp` and `end_dp`.
fn band_span(start_dp: f32, end_dp: f32, scale: f32) -> (f32, f32) {
    (start_dp / scale, (end_dp - start_dp).max(0.) / scale)
}

#[cfg(not(test))]
fn observe(_name: impl FnOnce() -> String, element: gpui::Div) -> gpui::Div {
    element
}

#[cfg(test)]
fn observe(name: impl FnOnce() -> String, element: gpui::Div) -> gpui::Div {
    let key = name();
    element.child(
        gpui::canvas(
            move |bounds, _, _| fade_tests::record(key.clone(), bounds),
            |_, (), _, _| {},
        )
        .absolute()
        .size_full(),
    )
}

/// The wash's fade at the window's four edges (`missing`), in bands of the
/// window's colour: where two edges meet, two bands laid over each other
/// leave the product of what each lets through, as a Gaussian blur fades at
/// a corner. Every seam derives both sides from one snapped device-pixel
/// cutoff so adjacent bands meet without gap or overlap at any scale.
fn edge_fade(width: f32, height: f32, scale: f32, bg: gpui::Rgba) -> Vec<AnyElement> {
    let scale = scale.max(1e-3);
    let with = |alpha: f32| gpui::Rgba { a: alpha, ..bg };
    let (w_dp, h_dp) = (snap_dp(width, scale), snap_dp(height, scale));
    let cut = |band: usize| snap_dp(band as f32 * FADE_BAND, scale);
    let mut bands = Vec::with_capacity(FADE_BANDS * 4);
    for band in 0..FADE_BANDS {
        let near = band as f32 * FADE_BAND;
        let (inner, outer) = (missing(near + FADE_BAND), missing(near));
        let (d0, d1) = (cut(band), cut(band + 1));
        let (top_y, top_h) = band_span(d0, d1, scale);
        let (bottom_y, bottom_h) = band_span(h_dp - d1, h_dp - d0, scale);
        let (left_x, left_w) = band_span(d0, d1, scale);
        let (right_x, right_w) = band_span(w_dp - d1, w_dp - d0, scale);
        let far_slot = FADE_BANDS - 1 - band;
        // Top, bottom, left and right: nominal geometry for `frost::note`,
        // snapped placement for GPUI, gradient direction, and stops.
        let edges = [
            (
                0.,
                near,
                width,
                FADE_BAND,
                None,
                Some((top_y, top_h)),
                frost::Toward::Down,
                outer,
                inner,
                ("top", band),
            ),
            (
                0.,
                height - near - FADE_BAND,
                width,
                FADE_BAND,
                None,
                Some((bottom_y, bottom_h)),
                frost::Toward::Down,
                inner,
                outer,
                ("bottom", far_slot),
            ),
            (
                near,
                0.,
                FADE_BAND,
                height,
                Some((left_x, left_w)),
                None,
                frost::Toward::Right,
                outer,
                inner,
                ("left", band),
            ),
            (
                width - near - FADE_BAND,
                0.,
                FADE_BAND,
                height,
                Some((right_x, right_w)),
                None,
                frost::Toward::Right,
                inner,
                outer,
                ("right", far_slot),
            ),
        ];
        for (x, y, w, h, horiz, vert, toward, from, to, (side, slot)) in edges {
            let rect = gpui::Bounds::new(gpui::point(px(x), px(y)), gpui::size(px(w), px(h)));
            let angle = if matches!(toward, frost::Toward::Down) {
                180.
            } else {
                90.
            };
            frost::note(
                rect,
                rect,
                frost::Fill::Gradient {
                    toward,
                    from: with(from),
                    to: with(to),
                    start: 0.,
                    end: 1.,
                },
                1.,
            );
            let mut strip = div().absolute().bg(linear_gradient(
                angle,
                linear_color_stop(with(from), 0.),
                linear_color_stop(with(to), 1.),
            ));
            strip = match (horiz, vert) {
                (Some((sx, sw)), None) => strip.top_0().h_full().left(px(sx)).w(px(sw)),
                (None, Some((sy, sh))) => strip.left_0().w_full().top(px(sy)).h(px(sh)),
                _ => strip,
            };
            bands.push(observe(|| format!("edge-{side}-{slot}"), strip).into_any_element());
        }
    }
    bands
}

/// The veil the wash is seen through: the window's colour, thinnest at the
/// top, its four stops as three bands, as GPUI's gradients have two. Each
/// band's top and bottom are shares of the window's height, paired with its
/// alpha at each.
const VEIL: [(f32, f32, f32, f32); 3] = [
    (0., 0.38, 0.58, 0.74),
    (0.38, 0.72, 0.74, 0.90),
    (0.72, 1., 0.90, 0.95),
];

/// The veil laid over the wash: each band's top and bottom are snapped to a
/// shared device-pixel cutoff so adjacent bands meet without leaving an
/// unveiled 1-pixel line or a double-blended overlap at any window size or
/// display scale.
fn veil(width: f32, height: f32, scale: f32, bg: gpui::Rgba) -> Vec<AnyElement> {
    let scale = scale.max(1e-3);
    let with = |alpha: f32| gpui::Rgba { a: alpha, ..bg };
    let mut bands = Vec::with_capacity(VEIL.len());
    for (index, (from, to, alpha_from, alpha_to)) in VEIL.into_iter().enumerate() {
        let rect = gpui::Bounds::new(
            gpui::point(px(0.), px(height * from)),
            gpui::size(px(width), px(height * (to - from))),
        );
        frost::note(
            rect,
            rect,
            frost::Fill::Gradient {
                toward: frost::Toward::Down,
                from: with(alpha_from),
                to: with(alpha_to),
                start: 0.,
                end: 1.,
            },
            1.,
        );
        let (y0, y1) = (snap_dp(height * from, scale), snap_dp(height * to, scale));
        let (top, band) = band_span(y0, y1, scale);
        bands.push(
            observe(
                || format!("veil-{index}"),
                div()
                    .absolute()
                    .left_0()
                    .top(px(top))
                    .w_full()
                    .h(px(band))
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(with(alpha_from), 0.),
                        linear_color_stop(with(alpha_to), 1.),
                    )),
            )
            .into_any_element(),
        );
    }
    bands
}

impl Shell {
    /// Up next's card in its place, flying in as it opens and out once it
    /// closes (24 points from the right, fading, eased by `upnext::cubic_out`); with
    /// reduced motion it simply comes and goes. Returns whether it is still
    /// flying.
    fn card(
        &mut self,
        height: f32,
        washed: bool,
        cx: &mut Context<Self>,
    ) -> (Option<AnyElement>, bool) {
        let now = Instant::now();
        let still = crate::platform::reduce_motion();
        let open = self.player.read(cx).open;
        match &mut self.card {
            Some(card) if open && card.closing.is_some() => {
                self.card = None;
            }
            Some(card) if !open && card.closing.is_none() => {
                crate::debug(format_args!("up next: closed"));
                card.closing = Some(now);
            }
            _ => {}
        }
        if open && self.card.is_none() {
            let (link, player) = (self.link.clone(), self.player.clone());
            crate::debug(format_args!(
                "up next: open, {}",
                if self.pushed(cx) {
                    "moving the page over"
                } else {
                    "over the page"
                }
            ));
            self.card = Some(Card {
                card: cx.new(|cx| UpNextCard::new(link, player, cx)),
                opened: now,
                closing: None,
            });
        }
        let Some(card) = &self.card else {
            return (None, false);
        };
        let (shown, flying) = match card.closing {
            Some(at) => {
                let t = moves::progress(moves::since(at, now), upnext::FLY_OUT_MS);
                if still || t >= 1. {
                    self.card = None;
                    return (None, false);
                }
                (1. - upnext::cubic_out(t), true)
            }
            None if still => (1., false),
            None => {
                let t = moves::progress(moves::since(card.opened, now), upnext::FLY_IN_MS);
                (upnext::cubic_out(t), t < 1.)
            }
        };
        let over = !self.pushed(cx);
        card.card.update(cx, |card, _| {
            card.over = over;
            card.washed = washed;
        });
        let element = div()
            .absolute()
            .top(px(upnext::TOP))
            .right(px(upnext::RIGHT - upnext::FLY_X * (1. - shown)))
            .w(px(upnext::WIDTH))
            .h(px((height - upnext::TOP - upnext::BOTTOM).max(0.)))
            .opacity(shown)
            .child(card.card.clone())
            .into_any_element();
        (Some(element), flying)
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        crate::carry::settle(cx);
        if let Some(devices) = self.left_devices.take()
            && devices.read(cx).holds_keys(window, cx)
        {
            window.focus(&self.focus, cx);
        }
        theme::flush_soft(window, cx);
        let now = moves::now();
        let size_now = window.viewport_size();
        let (width, height) = (f32::from(size_now.width), f32::from(size_now.height));
        self.width = width;
        self.height = height;
        // With room, Up next's card moves the page over: each page is laid
        // out in the window less the rail.
        let rail = if self.pushed(cx) { upnext::RAIL } else { 0. };
        if upnext::rail(cx) != rail {
            cx.set_global(upnext::Rail(rail));
        }
        let still = crate::platform::reduce_motion();
        cx.set_reduce_motion(still);
        let mut animating = false;
        let mut layers: Vec<AnyElement> = Vec::new();
        let shown = self.shown();
        // Up next's card frosts what is behind it: what is drawn is noted
        // for it, from the window's colour up, while it is shown.
        let frosted = self.card.is_some() || self.player.read(cx).open;
        frost::begin(frosted);
        let whole = gpui::Bounds::new(
            gpui::point(px(0.), px(0.)),
            gpui::size(px(width), px(height)),
        );
        frost::note(whole, whole, frost::Fill::Solid(theme::bg()), 1.);

        // The page that arrives is shown once it is ready, or after a
        // quarter of a second as it is; a cover waiting for it is aimed then.
        let ready = || match shown {
            Shown::Wall => self.wall.read(cx).ready(),
            _ => shown.ready(cx),
        };
        if self.arrival.ready.is_none()
            && (ready() || now.duration_since(self.arrival.started) >= moves::READY_WITHIN)
        {
            crate::debug(format_args!(
                "page: shown after {:.0} ms{}",
                moves::since(self.arrival.started, now),
                if ready() { "" } else { ", not ready" }
            ));
            self.arrival.ready = Some(now);
            self.aim(width, height, now, cx);
        }

        // The wash: the colours the pages borrowed, the last over the ones
        // before, from edge to edge behind the title bar, the page and the
        // player bar, under a veil of the window's colour that is thinnest
        // at the top. A new colour comes up over the last; the same stays;
        // a page with none lets them ebb away.
        if shown.bannered()
            && let Some((key, image)) = shown.wash(cx)
            && self.tints.last().is_none_or(|top| top.key != key)
        {
            let since = if still {
                now.checked_sub(std::time::Duration::from_secs(1))
                    .unwrap_or(now)
            } else {
                now
            };
            self.tints.push(Tint { key, image, since });
            self.ebbing = None;
        }
        if shown.bannered() {
            self.ebbing = None;
        }
        // The colours under the last go once it is up.
        if let Some(top) = self.tints.last()
            && moves::since(top.since, now) >= moves::TINT_MS
            && self.tints.len() > 1
        {
            let last = self.tints.len() - 1;
            self.tints.drain(..last);
        }
        let ebb = match self.ebbing {
            Some(at) if still => {
                let _ = at;
                self.tints.clear();
                self.ebbing = None;
                0.
            }
            Some(at) => {
                let t = moves::progress(moves::since(at, now), moves::EBB_MS);
                if t >= 1. {
                    self.tints.clear();
                    self.ebbing = None;
                }
                1. - moves::ease_out(t)
            }
            None => 1.,
        };
        let washed = !self.tints.is_empty();
        let top = self.tints.len().saturating_sub(1);
        for (at, tint) in self.tints.iter().enumerate() {
            let up = if at == top {
                moves::ease(moves::progress(
                    moves::since(tint.since, now),
                    moves::TINT_MS,
                ))
            } else {
                1.
            };
            animating |= up < 1.;
            layers.push(wash_layer(Arc::clone(&tint.image), up * ebb, width, height));
        }
        animating |= self.ebbing.is_some();
        if washed {
            let bg = theme::bg();
            let scale = window.scale_factor();
            layers.extend(edge_fade(width, height, scale, bg));
            layers.extend(veil(width, height, scale, bg));
        }

        let mut pages: Vec<AnyElement> = Vec::new();
        if self.arrival.holds_ground(now, theme::dark()) {
            let height = crate::banner::HEIGHT - shown.top(cx).min(crate::banner::SLIDE);
            pages.push(
                crate::banner::on_dark(div().absolute().top_0().w_full().h(px(height)))
                    .into_any_element(),
            );
        }
        if let Some((left, from)) = &self.leaving {
            if let Some(opacity) = self.arrival.outgoing(now, *from) {
                animating = true;
                pages.push(
                    div()
                        .absolute()
                        .size_full()
                        .opacity(opacity)
                        .child(frost::faded(opacity, left.element(&self.wall, height)))
                        .into_any_element(),
                );
            } else {
                self.leaving = None;
            }
        }
        // Keep rendering the incoming page while hidden so it can load its pictures.
        let (opacity, hop, look) = self.arrival.at(now);
        animating |= self.arrival.moving(now);
        shown.look(look, cx);
        pages.push(
            div()
                .absolute()
                .size_full()
                .top(px(hop))
                .opacity(opacity)
                .child(frost::faded(opacity, shown.element(&self.wall, height)))
                .into_any_element(),
        );
        // Under Lean back, while it covers the window whole, the page is not drawn.
        let covered = self
            .lean
            .as_ref()
            .is_some_and(|(lean, _)| lean.read(cx).covers());
        if covered {
            pages.clear();
        }
        // The page the measure of picture waits times, once it can be seen.
        let timed = match shown {
            Shown::Wall => Some("wall"),
            Shown::Artist(_) => Some("artist"),
            _ => None,
        };
        crate::waits::on_screen(timed.filter(|_| opacity > 0. && !covered));
        let content = div()
            .relative()
            .size_full()
            .children(pages)
            .into_any_element();
        let link = self.link.read(cx);
        let unconnected = link.unconnected();
        let server = link.net().map(|net| {
            let away = crate::away::said(&net);
            let card = self.connection_hovered.then(|| match (&away, &net.hub) {
                (Some(away), _) => Some(away.card(&crate::away::clock())),
                (None, Some(hub)) => Some(crate::away::fine_card(&hub.name)),
                (None, None) => None,
            });
            let shell = cx.entity().downgrade();
            frame::Server {
                // On a satellite, the computer the library is on.
                name: net
                    .hub
                    .as_ref()
                    .map_or_else(|| net.name.clone(), |hub| hub.name.clone())
                    .into(),
                away: away.is_some(),
                card: card
                    .flatten()
                    .map(|(first, then)| (first.into(), then.into())),
                bounds: Rc::clone(&self.connection_bounds),
                on_hover: std::rc::Rc::new(move |over, _, cx| {
                    let _ = shell.update(cx, |shell, cx| shell.hover_connection(over, cx));
                }),
            }
        });
        let launch_frame = {
            let wall = self.wall.read(cx);
            let inputs = crate::launch::Inputs {
                link,
                link_entity: Some(self.link.clone()),
                on_wall: matches!(shown, Shown::Wall) && !covered,
                listed: wall.listed(),
                confirmed_empty: wall.confirmed_empty(),
                wall_handles_blank: wall.handles_blank(),
                reconnecting: wall.reconnecting_name(link),
                title: wall.kind.title(),
                collection: wall.kind.name(),
                order: wall.order_label(),
                filter_count: wall.filter_count(),
                width,
                rail,
                height,
                now,
                now_ms: crate::away::now_ms(),
            };
            self.launch.frame(&inputs, window)
        };
        let (server, unconnected) = launch_frame.connection(server, unconnected);
        #[cfg(feature = "dev-tools")]
        let devices_dimmed = self.launch.hold_devices_dimmed();
        #[cfg(not(feature = "dev-tools"))]
        let devices_dimmed = false;
        #[cfg(feature = "dev-tools")]
        let hold_disconnected = self.launch.hold_disconnected();
        let content = if let Some(waiting) = launch_frame.page {
            if launch_frame.revealing {
                div()
                    .relative()
                    .size_full()
                    .child(content)
                    .child(waiting)
                    .into_any_element()
            } else {
                self.wall
                    .update(cx, |wall, cx| wall.close_index(window, cx));
                div()
                    .relative()
                    .size_full()
                    .child(waiting)
                    .into_any_element()
            }
        } else {
            content
        };
        let shell = cx.entity().downgrade();
        let on_tab: frame::OnTab = std::rc::Rc::new(move |tab, window, cx| {
            let _ = shell.update(cx, |shell, cx| {
                if !shell.is_on_tab(tab, cx) {
                    shell
                        .wall
                        .update(cx, |wall, cx| wall.close_filter_search(window, cx));
                    if shell.in_text_field(window, cx) {
                        window.focus(&shell.focus, cx);
                    }
                }
                shell.go(tab, cx);
            });
        });

        // The cover on its way: waiting where it was clicked, flying, then
        // holding where it lands until the page has stopped moving; or with
        // nowhere to land, fading where it stands.
        let mut flying: Option<AnyElement> = None;
        let settled = self.arrival.settled_at();
        let mut done = false;
        // Where it is going, read again each frame: the wall lays itself out
        // again on the frame it comes back, after the cover was aimed, and
        // a window resized meanwhile moves the banner's picture.
        let retarget = match self.carry.as_ref().map(|carry| &carry.target) {
            Some(Target::Wall(subject)) => self.tile_bounds(*subject, cx),
            Some(Target::Portrait(_)) => Some(Self::portrait_bounds(width, 0.)),
            _ => None,
        };
        if let Some(carry) = &mut self.carry {
            if retarget.is_none()
                && matches!(carry.target, Target::Wall(_))
                && matches!(carry.phase, Phase::Flying { .. } | Phase::Holding { .. })
            {
                // The catalog changed mid-flight. Fade at the current position.
                carry.from = moves::flight_at(carry.phase, carry.from, now).0;
                carry.phase = Phase::Dropping { start: now };
            }
            if let (Some(bounds), Phase::Flying { to, .. } | Phase::Holding { to }) =
                (retarget, &mut carry.phase)
            {
                *to = bounds;
            }
            carry.frames.push(now);
            animating = true;
            let (bounds, opacity, ended) = moves::flight_at(carry.phase, carry.from, now);
            if ended {
                match carry.phase {
                    Phase::Flying { to, .. } => carry.phase = Phase::Holding { to },
                    _ => done = true,
                }
            }
            if let Phase::Holding { .. } = carry.phase
                && settled.is_none_or(|settled| now >= settled)
            {
                done = true;
            }
            let along = match carry.phase {
                Phase::Flying { start, .. } => {
                    moves::fly_curve(moves::progress(moves::since(start, now), moves::FLY_MS))
                }
                Phase::Holding { .. } => 1.,
                _ => 0.,
            };
            if carry.round != (false, false) {
                // An artist's picture: each end drawn as it is drawn there,
                // the one it flies to coming in over the one it leaves
                // before that goes (`Flight`), and never reshaped on the way.
                let to_image = carry.to_image.clone().or_else(|| match &carry.target {
                    Target::Portrait(artist) => artist.read(cx).portrait(),
                    _ => None,
                });
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let face = |image: Option<Arc<RenderImage>>, round: bool, shown: f32| {
                    if round {
                        let d = w.min(h);
                        div()
                            .absolute()
                            .left(px((w - d) / 2.))
                            .top(px((h - d) / 2.))
                            .size(px(d))
                            .rounded_full()
                            .overflow_hidden()
                            .opacity(shown)
                            .bg(linear_gradient(
                                180.,
                                linear_color_stop(carry.ground.0, 0.),
                                linear_color_stop(carry.ground.1, 1.),
                            ))
                            .children(image.map(|image| theme::art_image(image, d, d / 2., 1.)))
                    } else {
                        // At its own shape, as tall as the box and centred
                        // across it, as the round one is.
                        let shape = image.as_ref().map_or(w / h.max(1.), |image| {
                            let size = image.size(0);
                            size.width.0.max(1) as f32 / size.height.0.max(1) as f32
                        });
                        let across = h * shape;
                        div()
                            .absolute()
                            .top_0()
                            .left(px((w - across) / 2.))
                            .w(px(across))
                            .h(px(h))
                            .opacity(shown)
                            .children(image.map(|image| {
                                img(image).size_full().object_fit(gpui::ObjectFit::Fill)
                            }))
                    }
                };
                let (leaving, coming) = moves::crossed(along);
                flying = Some(
                    div()
                        .absolute()
                        .left(bounds.origin.x)
                        .top(bounds.origin.y)
                        .w(px(w))
                        .h(px(h))
                        .opacity(opacity)
                        .child(face(carry.image.clone(), carry.round.0, leaving))
                        .child(face(to_image, carry.round.1, coming))
                        .into_any_element(),
                );
            } else {
                let radius = lerp(carry.radius.0, carry.radius.1, along);
                let side = f32::from(bounds.size.width);
                // The album's cover shadow comes in or goes out on the way,
                // as large as the cover is against the album's, so that it is
                // there already when the album's own cover takes its place.
                let cast = lerp(carry.shadow.0, carry.shadow.1, along);
                let album_side = match carry.phase {
                    Phase::Flying { to, .. } | Phase::Holding { to }
                        if carry.shadow.1 > carry.shadow.0 =>
                    {
                        to.size.width
                    }
                    _ => carry.from.size.width,
                };
                let scale = side / f32::from(album_side).max(1.);
                let (left, top) = (bounds.origin.x, bounds.origin.y - px(TITLE_BAR));
                let shade = (cast > 0.).then(|| {
                    let shadows = theme::elevation::cover()
                        .into_iter()
                        .map(|mut shadow| {
                            shadow.offset *= scale;
                            shadow.blur_radius *= scale;
                            // Faster than the cover where it fades in place:
                            // GPUI draws the shadow under the cover too.
                            shadow.color.a *= cast * opacity;
                            shadow
                        })
                        .collect();
                    div()
                        .absolute()
                        .left(left)
                        .top(top)
                        .size(px(side))
                        .rounded(px(radius))
                        .opacity(opacity)
                        .shadow(shadows)
                });
                let mut cover = div()
                    .debug_selector(|| "flying-cover".into())
                    .absolute()
                    .left(left)
                    .top(top)
                    .size(px(side))
                    .rounded(px(radius))
                    .opacity(opacity)
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(carry.ground.0, 0.),
                        linear_color_stop(carry.ground.1, 1.),
                    ));
                if let Some(image) = &carry.image {
                    cover = cover.child(theme::art_image(Arc::clone(image), side, radius, 1.));
                }
                // Clipped to the page, between the title bar and the player
                // bar, as the covers at both ends and their shadows are: an
                // album's may be partly gone up under the title bar.
                flying = Some(
                    div()
                        .absolute()
                        .top(px(TITLE_BAR))
                        .w(px(width))
                        .h(px((height - TITLE_BAR - PLAYER_BAR).max(0.)))
                        .overflow_hidden()
                        .children(shade)
                        .child(cover)
                        .into_any_element(),
                );
            }
        }
        if done {
            self.finish_carry(cx);
            flying = None;
        }
        if !self.move_frames.is_empty() {
            self.move_frames.push(now);
            if !animating {
                self.trace_move();
            }
        }
        if animating {
            window.request_animation_frame();
        }
        let inline_scrub = self.bar_covered();
        self.bar.update(cx, |bar, cx| {
            bar.washed = washed;
            bar.inline_scrub = inline_scrub;
            bar.ready_level = launch_frame.presentation.level;
            #[cfg(feature = "dev-tools")]
            bar.sync_hold_disconnected(hold_disconnected, cx);
            #[cfg(not(feature = "dev-tools"))]
            let _ = cx;
        });
        let (card, flying_card) = self.card(height, washed, cx);
        if card.is_none() {
            frost::forget(window);
        }
        if flying_card {
            window.request_animation_frame();
        }
        let toast = self
            .notices
            .read(cx)
            .shown()
            .filter(|notice| !(launch_frame.presentation.suppress_hub_toast && notice.hub_away))
            .map(|notice| {
                let above = notice.undo.is_some()
                    && self
                        .album_page()
                        .is_some_and(|album| album.read(cx).tracks_under_notice(height));
                crate::bar::toast(notice, above, width, still, window)
            });
        let devices_offered = matches!(self.link.read(cx).state, crate::link::State::Connected(_))
            && self.devices.read(cx).offered()
            && !devices_dimmed;

        div()
            // Two-finger swipes and mouse navigation buttons.
            .on_scroll(cx.listener(|shell, _: &gpui::ScrollEvent, window, cx| {
                if let Some(direction) = crate::platform::swiped() {
                    shell.travel(direction, window, cx);
                }
            }))
            .on_mouse_down(
                gpui::MouseButton::Navigate(Previous),
                cx.listener(|shell, _, window, cx| shell.back(window, cx)),
            )
            .on_mouse_down(
                gpui::MouseButton::Navigate(Next),
                cx.listener(|shell, _, window, cx| shell.travel(Next, window, cx)),
            )
            .relative()
            .size_full()
            .bg(theme::bg())
            .font_family(crate::platform::UI_FONT)
            // Base body text: 14 points on a 1.4 line height. GPUI's default
            // line height is taller, and every block of text grows with it.
            .text_size(px(theme::text::BODY))
            .line_height(gpui::relative(theme::text::BODY_LINE_HEIGHT))
            .text_color(theme::ink())
            .overflow_hidden()
            .children(layers)
            .child(
                div()
                    .absolute()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(frame::title_bar(
                        self.pages.can_move(Previous),
                        self.pages.can_move(Next),
                        self.pages.current().tab(),
                        self.shown().bannered(),
                        server,
                        unconnected,
                        cx.has_global::<crate::sandbox::Sandbox>(),
                        self.search.clone().into_any_element(),
                        frame::DevicesTab {
                            offered: devices_offered,
                            badge: devices_offered
                                .then(|| self.devices.read(cx).badge())
                                .flatten(),
                        },
                        cx.listener(|shell, _, window, cx| shell.back(window, cx)),
                        cx.listener(|shell, _, window, cx| shell.travel(Next, window, cx)),
                        on_tab,
                        window,
                    ))
                    .child(div().flex_1().min_h_0().child(content))
                    .child(self.bar.clone()),
            )
            // A picture on its way goes under Up next's card, as the banner's
            // picture it lands on or leaves does.
            .children(flying)
            .children(card)
            .children(self.lean.as_ref().map(|(lean, _)| lean.clone()))
            .children(toast.map(|t| ritornel_ui::layer(ritornel_ui::OverlayTier::Toast, t)))
            .children(crate::drawn::layer(window, cx))
    }
}

#[cfg(test)]
mod fade_tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use gpui::{
        Bounds, Context, IntoElement, ParentElement, Pixels, Render, Styled, Window, div, px, size,
    };

    use super::{FADE_BAND, FADE_BANDS, VEIL, edge_fade, missing, observe, snap_dp, veil};

    thread_local! {
        static RECORDED: RefCell<HashMap<String, Bounds<Pixels>>> = RefCell::new(HashMap::new());
    }

    pub(super) fn record(key: String, bounds: Bounds<Pixels>) {
        RECORDED.with_borrow_mut(|map| {
            map.insert(key, bounds);
        });
    }

    fn clear_recorded() {
        RECORDED.with_borrow_mut(HashMap::clear);
    }

    fn recorded(key: &str) -> Option<Bounds<Pixels>> {
        RECORDED.with_borrow(|map| map.get(key).copied())
    }

    #[test]
    fn half_the_wash_is_missing_at_the_edge_and_none_three_deviations_in() {
        assert!((missing(0.) - 0.5).abs() < 1e-3);
        assert!((missing(64.) - 0.158_7).abs() < 1e-3);
        assert!((missing(128.) - 0.022_75).abs() < 1e-3);
        assert!(missing(192.) < 0.002);
    }

    struct Backdrop;

    impl Render for Backdrop {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let viewport = window.viewport_size();
            let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
            let scale = window.scale_factor();
            let bg = crate::theme::bg();
            observe(
                || "backdrop-root".to_owned(),
                div()
                    .relative()
                    .size_full()
                    .overflow_hidden()
                    .children(edge_fade(width, height, scale, bg))
                    .children(veil(width, height, scale, bg)),
            )
        }
    }

    #[gpui::test]
    fn veil_and_edge_fade_bands_meet_without_gap_or_overlap(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| Backdrop);
        let veil_names = ["veil-0", "veil-1", "veil-2"];
        let top_names = [
            "edge-top-0",
            "edge-top-1",
            "edge-top-2",
            "edge-top-3",
            "edge-top-4",
            "edge-top-5",
        ];
        let bottom_names = [
            "edge-bottom-0",
            "edge-bottom-1",
            "edge-bottom-2",
            "edge-bottom-3",
            "edge-bottom-4",
            "edge-bottom-5",
        ];
        let left_names = [
            "edge-left-0",
            "edge-left-1",
            "edge-left-2",
            "edge-left-3",
            "edge-left-4",
            "edge-left-5",
        ];
        let right_names = [
            "edge-right-0",
            "edge-right-1",
            "edge-right-2",
            "edge-right-3",
            "edge-right-4",
            "edge-right-5",
        ];
        debug_assert_eq!(veil_names.len(), VEIL.len());
        debug_assert_eq!(top_names.len(), FADE_BANDS);

        // Cover integer and fractional scales (including 560 pt @ 2.1x, a
        // viewport smaller than the 192 pt fade reach, and heights where
        // rounding 0.38*h and 0.34*h independently split the 0.72*h seam).
        let scales = [1.0f32, 1.25, 1.333_333_4, 1.5, 2.0, 2.1, 3.0];
        let mut sizes: Vec<(f32, f32)> = vec![
            (120., 100.),
            (860., 560.),
            (861., 561.),
            (923., 665.),
            (1000., 671.),
            (1001., 674.),
            (1117., 749.),
            (1235., 924.),
            (1400., 999.),
            (1403., 1003.),
            (1440., 1009.),
        ];
        for h in 660..=685 {
            sizes.push((860. + (h - 660) as f32 * 7., h as f32));
        }

        for scale in scales {
            cx.simulate_scale_factor_change(scale);
            let expected_reach = snap_dp(FADE_BANDS as f32 * FADE_BAND, scale);
            for &(width, height) in &sizes {
                clear_recorded();
                cx.simulate_resize(size(px(width), px(height)));
                cx.update(|window, _| window.refresh());
                cx.run_until_parked();

                let root = recorded("backdrop-root");
                assert!(
                    root.is_some(),
                    "backdrop-root missing at {width}x{height} @{scale}x"
                );
                let root = root.unwrap_or_default();
                let bounds_of = |name: &str| {
                    let bounds = recorded(name);
                    assert!(
                        bounds.is_some(),
                        "{name} missing at {width}x{height} @{scale}x"
                    );
                    bounds.unwrap_or_default()
                };
                let assert_same_edge = |a: Pixels, b: Pixels, what: &str| {
                    let (a_dev, b_dev) = (f32::from(a) * scale, f32::from(b) * scale);
                    assert!(
                        (a_dev - b_dev).abs() < 1e-3,
                        "{what} at {width}x{height} @{scale}x: {a:?} ({a_dev} dp) vs {b:?} ({b_dev} dp)"
                    );
                };

                // Veil bands partition the full window height seamlessly.
                let veil_bounds: Vec<_> = veil_names.iter().map(|&name| bounds_of(name)).collect();
                if let Some(first) = veil_bounds.first() {
                    assert_same_edge(first.top(), root.top(), "veil top");
                }
                for pair in veil_bounds.windows(2) {
                    if let [above, below] = pair {
                        assert_same_edge(above.bottom(), below.top(), "veil seam");
                    }
                }
                if let Some(last) = veil_bounds.last() {
                    assert_same_edge(last.bottom(), root.bottom(), "veil bottom");
                }

                // Edge-fade bands close every seam and span the full fade reach.
                for (label, names, vertical, flush_start, flush_end) in [
                    ("top", &top_names, true, true, false),
                    ("bottom", &bottom_names, true, false, true),
                    ("left", &left_names, false, true, false),
                    ("right", &right_names, false, false, true),
                ] {
                    let bands: Vec<_> = names.iter().map(|&name| bounds_of(name)).collect();
                    if vertical {
                        if flush_start && let Some(first) = bands.first() {
                            assert_same_edge(
                                first.top(),
                                root.top(),
                                &format!("{label} top flush"),
                            );
                        }
                        if flush_end && let Some(last) = bands.last() {
                            assert_same_edge(
                                last.bottom(),
                                root.bottom(),
                                &format!("{label} bottom flush"),
                            );
                        }
                        if let (Some(first), Some(last)) = (bands.first(), bands.last()) {
                            let span_dp = f32::from(last.bottom() - first.top()) * scale;
                            assert!(
                                (span_dp - expected_reach).abs() < 1e-3,
                                "{label} extent at {width}x{height} @{scale}x: {span_dp} dp vs {expected_reach} dp"
                            );
                        }
                        for pair in bands.windows(2) {
                            if let [a, b] = pair {
                                assert_same_edge(a.bottom(), b.top(), &format!("{label} seam"));
                            }
                        }
                    } else {
                        if flush_start && let Some(first) = bands.first() {
                            assert_same_edge(
                                first.left(),
                                root.left(),
                                &format!("{label} left flush"),
                            );
                        }
                        if flush_end && let Some(last) = bands.last() {
                            assert_same_edge(
                                last.right(),
                                root.right(),
                                &format!("{label} right flush"),
                            );
                        }
                        if let (Some(first), Some(last)) = (bands.first(), bands.last()) {
                            let span_dp = f32::from(last.right() - first.left()) * scale;
                            assert!(
                                (span_dp - expected_reach).abs() < 1e-3,
                                "{label} extent at {width}x{height} @{scale}x: {span_dp} dp vs {expected_reach} dp"
                            );
                        }
                        for pair in bands.windows(2) {
                            if let [a, b] = pair {
                                assert_same_edge(a.right(), b.left(), &format!("{label} seam"));
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod notice_tests {
    use super::*;

    #[gpui::test]
    fn leaving_a_field_of_the_devices_page_gives_the_window_its_keys_back(
        cx: &mut gpui::TestAppContext,
    ) {
        for still in [false, true] {
            let (root, cx) = cx.add_window_view(|window, cx| {
                let link = crate::link::unlinked(cx);
                let state = AppState::new(link, cx);
                let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
                MainWindow::new(state, wall, window, cx)
            });
            let shell = root.read_with(cx, |root, _| root.shell.clone());
            shell.update(cx, |shell, cx| shell.go(Tab::Devices, cx));
            cx.run_until_parked();
            let devices = shell.read_with(cx, |shell, _| match shell.pages.current() {
                Page::Devices(devices) => Some(devices.clone()),
                _ => None,
            });
            let Some(devices) = devices else {
                unreachable!("the Devices page is open");
            };
            cx.update(|window, cx| {
                devices.update(cx, |devices, cx| devices.focus_field(window, cx));
            });
            let holds = cx.update(|window, cx| devices.read(cx).holds_keys(window, cx));
            assert!(holds);
            // Where motion is reduced the page left is not drawn again.
            shell.update(cx, |shell, cx| {
                shell.go(Tab::History, cx);
                if still {
                    shell.leaving = None;
                }
            });
            cx.run_until_parked();
            assert!(cx.refresh().is_ok());
            let focused = cx.update(|window, cx| shell.read(cx).focus.is_focused(window));
            assert!(focused, "still {still}");
        }
    }

    #[gpui::test]
    fn the_window_says_what_the_player_could_not_do(cx: &mut gpui::TestAppContext) {
        let (root, cx) = cx.add_window_view(|window, cx| {
            let link = crate::link::unlinked(cx);
            let state = AppState::new(link, cx);
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        let shell = root.read_with(cx, |root, _| root.shell.clone());
        cx.run_until_parked();
        assert!(cx.debug_bounds("toast").is_none());
        // Nothing is connected, so the call fails.
        let player = shell.read_with(cx, |shell, _| shell.player.clone());
        player.update(cx, |player, cx| {
            player.set_shuffle(true, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("toast").is_some());
        // And goes by itself.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(crate::notices::SHOWN_MS));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("toast").is_none());
    }

    #[gpui::test]
    fn gone_state_renders_and_clicks_look_again_through_shell(cx: &mut gpui::TestAppContext) {
        let link = cx.update(crate::link::unlinked);
        let link_for_window = link.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let state = AppState::new(link_for_window, cx);
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        link.update(cx, |link, cx| {
            link.state = crate::link::State::Away {
                why: crate::link::Why::Failed,
                message: Some("spawn failed".into()),
                data_dir: None,
            };
            cx.notify();
        });
        cx.run_until_parked();
        let bounds = cx
            .debug_bounds("launch-action")
            .unwrap_or_else(|| unreachable!("Look again button is rendered on Gone scene"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(
            link.read_with(cx, |link, _| match &link.state {
                crate::link::State::Away { message, .. } => {
                    message.as_deref() != Some("spawn failed")
                }
                _ => true,
            }),
            "clicking Look again through the composed Shell must invoke Link::look_again"
        );
    }

    #[gpui::test]
    fn dropping_session_closes_letter_index_when_wall_unmounts(cx: &mut gpui::TestAppContext) {
        let link = cx.update(crate::link::unlinked);
        let link_for_window = link.clone();
        let (root, cx) = cx.add_window_view(|window, cx| {
            let state = AppState::new(link_for_window, cx);
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        let shell = root.read_with(cx, |root, _| root.shell.clone());
        let wall = shell.read_with(cx, |s, _| s.wall.clone());
        let seeded_net = wall.update(cx, |w, cx| w.seed_for_overlay_test(cx));
        link.update(cx, |link, cx| {
            link.state = crate::link::State::Connected(Arc::clone(&seeded_net));
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        cx.update(|window, cx| {
            wall.update(cx, |w, cx| {
                w.open_index(
                    ritornel_ui::OverlayAnchor::Point(gpui::point(px(100.), px(120.))),
                    window,
                    cx,
                );
            });
        });
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| ritornel_ui::OverlayHost::is_active("wall-index", window, cx)),
            "letter index should be active before disconnect"
        );

        // Session drops: Shell unmounts Wall behind the waiting view and must
        // close wall-index so Tab isn't trapped and it doesn't pop back on reconnect.
        link.update(cx, |link, cx| {
            link.state = crate::link::State::Away {
                why: crate::link::Why::Failed,
                message: Some("spawn failed".into()),
                data_dir: None,
            };
            cx.emit(crate::link::LinkEvent::Away);
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert!(
            !cx.update(|window, cx| ritornel_ui::OverlayHost::is_active("wall-index", window, cx)),
            "wall-index must close when Shell unmounts Wall for a waiting screen"
        );
        assert!(
            !cx.update(|window, cx| ritornel_ui::OverlayHost::owns_focus(window, cx)),
            "OverlayHost must not trap Tab after session drop"
        );
    }

    #[gpui::test]
    fn devices_tab_is_dimmed_and_inert_until_connected(cx: &mut gpui::TestAppContext) {
        let link = cx.update(crate::link::unlinked);
        let link_for_window = link.clone();
        let (root, cx) = cx.add_window_view(|window, cx| {
            let state = AppState::new(link_for_window, cx);
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        let shell = root.read_with(cx, |root, _| root.shell.clone());
        assert!(cx.refresh().is_ok());

        let bounds = cx
            .debug_bounds("tab-Devices")
            .unwrap_or_else(|| unreachable!("Devices tab keeps its slot while looking"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        assert!(cx.refresh().is_ok());
        assert_eq!(
            shell.read_with(cx, |s, _| s.pages.current().tab()),
            Tab::Library,
            "Devices tab must be inert before a server session connects"
        );

        let wall = shell.read_with(cx, |s, _| s.wall.clone());
        let mut net = crate::net::Net::satellite(
            {
                let (send, _calls) = tokio::sync::mpsc::channel::<String>(1);
                let (_answers, receive) = tokio::sync::mpsc::channel(1);
                let _rt = crate::net::rt().enter();
                Arc::new(ritornel_client::Client::over_memory(send, receive))
            },
            true,
        );
        net.devices = true;
        let net = Arc::new(net);
        link.update(cx, |link, cx| {
            link.state = crate::link::State::Connected(Arc::clone(&net));
            cx.notify();
        });
        let _ = wall;
        assert!(cx.refresh().is_ok());
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        assert!(cx.refresh().is_ok());
        assert_eq!(
            shell.read_with(cx, |s, _| s.pages.current().tab()),
            Tab::Devices,
            "Devices tab becomes interactive once connected to a capable server"
        );
    }

    #[gpui::test]
    fn hub_away_toast_is_suppressed_at_presentation_time_without_hiding_other_notices(
        cx: &mut gpui::TestAppContext,
    ) {
        // Connecting starts reads, which are answered from a network thread.
        // GPUI fails a test for that unless it allows parking.
        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        let link_for_window = link.clone();
        let (root, cx) = cx.add_window_view(|window, cx| {
            let state = AppState::new(link_for_window, cx);
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        let shell = root.read_with(cx, |root, _| root.shell.clone());
        let notices = shell.read_with(cx, |s, _| s.notices.clone());
        assert!(cx.refresh().is_ok());

        // Connect to a satellite whose hub has already been unreachable past
        // the 5-second quiet window, emitting Connected before Shell draws Away.
        let mut net = crate::net::Net::satellite(
            {
                let (send, _calls) = tokio::sync::mpsc::channel::<String>(1);
                let (_answers, receive) = tokio::sync::mpsc::channel(1);
                let _rt = crate::net::rt().enter();
                Arc::new(ritornel_client::Client::over_memory(send, receive))
            },
            true,
        );
        let past = crate::away::now_ms() - crate::away::QUIET_MS - 1_000;
        net.hub = Some(ritornel_contract::HubStatus {
            server_id: ritornel_contract::Id::from_bytes([7; 16]).into(),
            name: "Studio Mac".into(),
            library_id: ritornel_contract::Id::from_bytes([8; 16]).into(),
            epoch: 1,
            routes: Vec::new(),
            linked_at_ms: 0,
            answers: Some(false),
            since_at_ms: Some(past),
            route: None,
            problem: None,
        });
        let net = Arc::new(net);
        link.update(cx, |link, cx| {
            link.state = crate::link::State::Connected(Arc::clone(&net));
            cx.emit(crate::link::LinkEvent::Connected(Arc::clone(&net)));
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert!(
            notices.read_with(cx, |n, _| n.shown().is_some_and(|n| n.hub_away)),
            "Player records the hub-away notice"
        );
        assert!(
            cx.debug_bounds("toast").is_none(),
            "Shell must suppress the duplicate hub-away toast while Library shows Away"
        );

        // Switching to History shows the toast; returning to Library hides it again.
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("toast").is_some(),
            "Hub-away toast appears on other tabs"
        );
        shell.update(cx, |s, cx| s.go(Tab::Library, cx));
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("toast").is_none(),
            "Returning to Library immediately hides the duplicate hub-away toast"
        );

        // Unrelated notices remain visible while on the Away Library screen.
        notices.update(cx, |n, cx| n.say("Unrelated notice", cx));
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("toast").is_some(),
            "Unrelated notices must still display while hub-away is suppressed"
        );
    }
}

#[cfg(test)]
mod scrub_isolation_tests {
    use ritornel_contract::{QueueEntryId, RecordingId, TrackId};
    use std::time::Duration;

    use gpui::{
        MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput,
        VisualContext as _, point,
    };
    use ritornel_contract::{Event, PlaybackEvent, PlaybackState, ProgressEvent};

    use super::*;
    use crate::link::LinkEvent;

    fn playback_state(revision: u64, status: &str, entry: Id, position_ms: u64) -> PlaybackState {
        serde_json::from_value(serde_json::json!({
            "revision": revision,
            "status": status,
            "positionMs": position_ms,
            "durationMs": 120_000,
            "volume": 1.0,
            "muted": false,
            "shuffle": false,
            "repeat": "off",
            "queueRevision": 1,
            "queueLength": 2,
            "entryId": QueueEntryId::from(entry),
            "output": {"name": "null", "mode": "shared", "sampleRateHz": 44100, "channels": 2}
        }))
        .unwrap_or_else(|err| unreachable!("invented playback state parses: {err}"))
    }

    struct Mounted {
        root: Entity<MainWindow>,
        link: Entity<Link>,
        shell: Entity<Shell>,
        bar: Entity<PlayerBar>,
        scrub: Entity<ScrubBar>,
    }

    fn mount_main(cx: &mut gpui::TestAppContext) -> (Mounted, &mut gpui::VisualTestContext) {
        let link = cx.update(crate::link::unlinked);
        let link_for_window = link.clone();
        let (root, cx) = cx.add_window_view(|window, cx| {
            let state = AppState::new(link_for_window, cx);
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        cx.run_until_parked();
        let (shell, scrub) = root.read_with(cx, |root, _| (root.shell.clone(), root.scrub.clone()));
        let bar = shell.read_with(cx, |shell, _| shell.bar.clone());
        (
            Mounted {
                root,
                link,
                shell,
                bar,
                scrub,
            },
            cx,
        )
    }

    #[gpui::test]
    fn choosing_a_collection_returns_keys_to_the_wall(cx: &mut gpui::TestAppContext) {
        let (Mounted { shell, .. }, cx) = mount_main(cx);
        let wall = shell.read_with(cx, |s, _| s.wall.clone());
        for kind in [WallKind::Albums, WallKind::Albums, WallKind::Artists] {
            cx.update(|window, cx| window.focus_next(cx));
            assert!(!cx.update(|window, cx| shell.read(cx).focus.is_focused(window)));
            wall.update(cx, |_, cx| cx.emit(Choice::Collection(kind)));
            assert!(cx.update(|window, cx| shell.read(cx).focus.is_focused(window)));
        }
    }

    #[gpui::test]
    fn release_links_leave_each_collection_intact(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::RecordType::{Ep, Single};
        let (Mounted { shell, .. }, cx) = mount_main(cx);
        let wall = shell.read_with(cx, |s, _| s.wall.clone());
        let choose =
            |choice, cx: &mut gpui::VisualTestContext| wall.update(cx, |_, cx| cx.emit(choice));
        let view = |cx: &mut gpui::VisualTestContext| {
            shell.read_with(cx, |s, _| {
                let Page::Library { visit, detour } = s.pages.current() else {
                    unreachable!("in Library")
                };
                let release = visit.rules.active().find_map(|r| match r {
                    crate::wall::Rule::Type(kind) => Some(kind),
                    _ => None,
                });
                (visit.kind, release, *detour)
            })
        };
        let albums = Choice::Collection(WallKind::Albums);
        choose(albums, cx);
        choose(Choice::Filter(Some(crate::wall::Rule::Type(Single))), cx);
        wall.update(cx, |w, _| w.top = 400.);
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        shell.update(cx, |s, cx| s.go(Tab::Library, cx));
        assert_eq!(view(cx), (WallKind::Albums, Some(Single), false));
        choose(Choice::Collection(WallKind::Artists), cx);
        choose(Choice::Collection(WallKind::Albums), cx);
        assert_eq!(view(cx), (WallKind::Albums, Some(Single), false));
        assert_eq!(wall.read_with(cx, |w, _| w.top), 400.);
        shell.update_in(cx, |s, window, cx| s.open_release(Ep, window, cx));
        assert_eq!(view(cx), (WallKind::Albums, Some(Ep), true));
        choose(
            Choice::Order(crate::wall::order_named("year").unwrap_or_else(|| unreachable!())),
            cx,
        );
        choose(Choice::Filter(None), cx);
        assert_eq!(view(cx), (WallKind::Albums, None, true));
        choose(Choice::Collection(WallKind::Albums), cx);
        assert_eq!(view(cx), (WallKind::Albums, Some(Single), false));
        assert_eq!(wall.read_with(cx, |w, _| w.order.id), "artist");
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(view(cx), (WallKind::Albums, None, true));
        assert_eq!(wall.read_with(cx, |w, _| w.order.id), "year");
        shell.update(cx, |s, cx| s.go(Tab::Library, cx));
        assert_eq!(view(cx), (WallKind::Albums, Some(Single), false));
        choose(Choice::Filter(None), cx);
        assert_eq!(view(cx), (WallKind::Albums, None, false));
    }

    #[gpui::test]
    fn library_visits_survive_search_and_playback(cx: &mut gpui::TestAppContext) {
        let (Mounted { shell, link, .. }, cx) = mount_main(cx);
        let wall = shell.read_with(cx, |s, _| s.wall.clone());
        let player = shell.read_with(cx, |s, _| s.player.clone());
        wall.update(cx, |_, cx| cx.emit(Choice::Collection(WallKind::Albums)));
        wall.update(cx, |w, _| w.top = 320.);
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        shell.update(cx, |s, cx| s.go(Tab::Library, cx));
        wall.update(cx, |w, _| w.top = 800.);
        wall.update(cx, |_, cx| cx.emit(Choice::Collection(WallKind::Artists)));
        let travel = |cx: &mut gpui::VisualTestContext, direction| {
            shell.update_in(cx, |s, window, cx| s.travel(direction, window, cx));
            wall.read_with(cx, |w, _| (w.kind, w.top))
        };
        assert_eq!(travel(cx, Previous), (WallKind::Albums, 800.));
        travel(cx, Previous);
        assert_eq!(travel(cx, Previous), (WallKind::Albums, 320.));
        let entry = Id::from_bytes([29; 16]);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(2, "playing", entry, 5_000),
                },
            ))));
        });
        shell.update(cx, |s, cx| s.toggle_card(Some(true), cx));
        cx.dispatch_action(crate::frame::Find);
        assert!(cx.update(|window, cx| shell.read(cx).search.read(cx).focused(window, cx)));
        cx.dispatch_action(crate::frame::Forward);
        assert!(shell.read_with(cx, |s, _| matches!(s.pages.current(), Page::History(_))));
        assert_eq!(travel(cx, Next), (WallKind::Albums, 800.));
        assert_eq!(travel(cx, Next).0, WallKind::Artists);
        assert!(cx.update(|window, cx| shell.read(cx).focus.is_focused(window)));
        player.read_with(cx, |player, _| {
            let state = player
                .state
                .as_ref()
                .unwrap_or_else(|| unreachable!("playing"));
            assert_eq!(state.entry_id, Some(entry.into()));
            assert_eq!((state.queue_revision, state.queue_length), (1, 2));
        });
        travel(cx, Previous);
        shell.update(cx, |s, cx| s.go(Tab::Playlists, cx));
        assert!(!shell.read_with(cx, |s, _| s.pages.can_move(Next)));
        shell.update(cx, |s, cx| s.go(Tab::Library, cx));
        assert_eq!(wall.read_with(cx, |w, _| w.kind), WallKind::Artists);
    }

    #[gpui::test]
    fn playback_progress_ticks_re_render_only_scrub_bar(cx: &mut gpui::TestAppContext) {
        let (
            Mounted {
                link,
                shell,
                bar,
                scrub,
                ..
            },
            cx,
        ) = mount_main(cx);
        let entry = Id::from_bytes([7; 16]);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(1, "playing", entry, 10_000),
                },
            ))));
        });
        cx.run_until_parked();

        let before = (
            shell.read_with(cx, |shell, _| shell.renders),
            bar.read_with(cx, |bar, _| bar.renders),
            scrub.read_with(cx, |scrub, _| scrub.renders),
        );

        for _ in 0..4 {
            cx.executor().advance_clock(Duration::from_millis(250));
            cx.run_until_parked();
        }
        for position_ms in [15_000, 16_000] {
            link.update(cx, |_, cx| {
                cx.emit(LinkEvent::Server(Event::Progress(ProgressEvent {
                    player_id: None,
                    entry_id: entry.into(),
                    position_ms,
                    playing: true,
                })));
            });
            cx.run_until_parked();
        }

        let after = (
            shell.read_with(cx, |shell, _| shell.renders),
            bar.read_with(cx, |bar, _| bar.renders),
            scrub.read_with(cx, |scrub, _| scrub.renders),
        );
        assert_eq!(
            after.0, before.0,
            "Shell must not re-render on progress ticks"
        );
        assert_eq!(
            after.1, before.1,
            "PlayerBar must not re-render on progress ticks"
        );
        assert!(
            after.2 >= before.2 + 3 && after.2 < before.2 + 6,
            "ScrubBar should re-render on quantized ticks without 4 Hz churn: {} -> {}",
            before.2,
            after.2
        );
        let player = shell.read_with(cx, |shell, _| shell.player.clone());
        assert!(player.read_with(cx, |player, _| player.position()) >= 16_000);

        // Pausing stops the ticker completely.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(2, "paused", entry, 16_000),
                },
            ))));
        });
        cx.run_until_parked();
        let paused_scrub = scrub.read_with(cx, |scrub, _| scrub.renders);
        cx.executor().advance_clock(Duration::from_millis(1_100));
        cx.run_until_parked();
        assert_eq!(
            scrub.read_with(cx, |scrub, _| scrub.renders),
            paused_scrub,
            "ScrubBar must stop ticking when paused"
        );
    }

    #[gpui::test]
    fn dragging_the_scrub_bar_seeks_without_waking_shell_or_player_bar(
        cx: &mut gpui::TestAppContext,
    ) {
        let (
            Mounted {
                link,
                shell,
                bar,
                scrub,
                ..
            },
            cx,
        ) = mount_main(cx);
        let entry = Id::from_bytes([8; 16]);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(1, "playing", entry, 10_000),
                },
            ))));
        });
        cx.run_until_parked();

        let bounds = cx.debug_bounds("bar-seek");
        assert!(bounds.is_some(), "seek track is drawn in ScrubBar");
        let bounds = bounds.unwrap_or_default();
        let mid_y = bounds.origin.y + bounds.size.height / 2.;
        let at = |frac: f32| point(bounds.origin.x + bounds.size.width * frac, mid_y);

        // Hover and start the drag so hover styling settles before counting
        // mid-drag renders.
        cx.update(|window, cx| {
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: at(0.25),
                    pressed_button: None,
                    modifiers: gpui::Modifiers::default(),
                }),
                cx,
            );
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: at(0.25),
                    modifiers: gpui::Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            scrub.read_with(cx, |scrub, _| scrub.is_held()),
            "MouseDown at {:?} inside {:?} should start a seek drag (seek_bounds={:?})",
            at(0.25),
            bounds,
            scrub.read_with(cx, |scrub, _| scrub.track_bounds())
        );

        let before = (
            shell.read_with(cx, |shell, _| shell.renders),
            bar.read_with(cx, |bar, _| bar.renders),
            scrub.read_with(cx, |scrub, _| scrub.renders),
        );
        for frac in [0.40, 0.55, 0.75] {
            cx.update(|window, cx| {
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position: at(frac),
                        pressed_button: Some(MouseButton::Left),
                        modifiers: gpui::Modifiers::default(),
                    }),
                    cx,
                );
            });
            cx.run_until_parked();
        }
        let mid_drag = (
            shell.read_with(cx, |shell, _| shell.renders),
            bar.read_with(cx, |bar, _| bar.renders),
            scrub.read_with(cx, |scrub, _| scrub.renders),
        );
        assert_eq!(
            mid_drag.0, before.0,
            "Shell must not re-render during seek drag"
        );
        assert_eq!(
            mid_drag.1, before.1,
            "PlayerBar must not re-render during seek drag"
        );
        assert!(
            mid_drag.2 >= before.2 + 3,
            "ScrubBar should re-render on each drag move: {} -> {}",
            before.2,
            mid_drag.2
        );

        cx.update(|window, cx| {
            window.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: at(0.75),
                    modifiers: gpui::Modifiers::default(),
                    click_count: 1,
                }),
                cx,
            );
        });
        cx.run_until_parked();

        let player = shell.read_with(cx, |shell, _| shell.player.clone());
        let pos = player.read_with(cx, |player, _| player.position());
        assert!(
            (85_000..=95_000).contains(&pos),
            "releasing at 75% of 120s should seek near 90s, got {pos} ms"
        );
    }

    /// GPUI's tree holds only what is rendered in a frame, so for a reader to
    /// keep the page it is rendered in each, whatever asked for the frame.
    ///
    /// `MainWindow::reader` goes round the activation, so this stays green
    /// without the call to `is_a11y_active`. GPUI 0.3.16 has
    /// `simulate_accessibility_activation`: once the pin is there, use it in
    /// place of the field, and look for the page in `debug_a11y_tree_json`.
    #[gpui::test]
    fn partial_draws_render_the_page_for_a_screen_reader(cx: &mut gpui::TestAppContext) {
        let (
            Mounted {
                root,
                link,
                shell,
                bar,
                scrub,
            },
            cx,
        ) = mount_main(cx);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(1, "playing", Id::from_bytes([16; 16]), 10_000),
                },
            ))));
        });
        cx.run_until_parked();
        let artwork = shell.read_with(cx, |shell, _| shell.artwork.clone());
        let renders = |cx: &mut gpui::VisualTestContext| {
            (
                shell.read_with(cx, |shell, _| shell.renders),
                bar.read_with(cx, |bar, _| bar.renders),
                scrub.read_with(cx, |scrub, _| scrub.renders),
            )
        };
        for reader in [false, true, false] {
            root.update(cx, |root, cx| {
                root.reader = reader;
                cx.notify();
            });
            // The first cached draw after a reader has gone renders the page.
            cx.run_until_parked();

            let before = renders(cx);
            cx.executor().advance_clock(Duration::from_millis(1_010));
            cx.run_until_parked();
            let ticked = renders(cx);
            assert!(ticked.2 > before.2, "the seek bar ticks");
            let drawn = ticked.2 - before.2;
            let expected = if reader { drawn } else { 0 };
            assert_eq!(
                (ticked.0 - before.0, ticked.1 - before.1),
                (expected, expected),
                "page and player bar at {drawn} ticks, reader {reader}"
            );

            artwork.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
            let covered = renders(cx);
            let expected = usize::from(reader);
            assert_eq!(
                (covered.0 - ticked.0, covered.1 - ticked.1),
                (expected, expected),
                "page and player bar when the cover chooser changes, reader {reader}"
            );
        }
    }

    #[gpui::test]
    fn clock_alone_asks_for_frames_that_render_the_page(cx: &mut gpui::TestAppContext) {
        let (
            Mounted {
                root, link, scrub, ..
            },
            cx,
        ) = mount_main(cx);
        // The middle of a track, where half its fill steps, and an unknown length.
        for (revision, duration_ms) in [(1, Some(240_000)), (2, None)] {
            // Paused, the position holds still while the test looks.
            let mut state = playback_state(revision, "paused", Id::from_bytes([17; 16]), 119_505);
            state.duration_ms = duration_ms;
            link.update(cx, |_, cx| {
                cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                    PlaybackEvent {
                        player_id: None,
                        state,
                    },
                ))));
            });
            for reader in [false, true, false] {
                root.update(cx, |root, cx| {
                    root.reader = reader;
                    cx.notify();
                });
                cx.run_until_parked();
                let wait = scrub.read_with(cx, |scrub, cx| scrub.next_tick(cx));
                assert_eq!(
                    wait == Duration::from_secs(1),
                    reader,
                    "{wait:?} with length {duration_ms:?}, reader {reader}"
                );
            }
        }
    }

    /// Servers say 0 for a length that they do not know.
    #[gpui::test]
    fn clock_goes_on_by_the_second_where_the_length_is_zero(cx: &mut gpui::TestAppContext) {
        let (
            Mounted {
                root,
                link,
                shell,
                scrub,
                ..
            },
            cx,
        ) = mount_main(cx);
        let mut state = playback_state(1, "playing", Id::from_bytes([18; 16]), 119_505);
        state.duration_ms = Some(0);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state,
                },
            ))));
        });
        root.update(cx, |root, cx| {
            root.reader = true;
            cx.notify();
        });
        cx.run_until_parked();
        let player = shell.read_with(cx, |shell, _| shell.player.clone());
        let position = |cx: &mut gpui::VisualTestContext| {
            player.read_with(cx, |player, _| {
                assert!(player.advancing());
                player.position()
            })
        };
        // The position goes on in real time while the test looks.
        let from = position(cx);
        let wait = scrub.read_with(cx, |scrub, cx| scrub.next_tick(cx));
        let to = position(cx);
        assert!(from >= 119_505, "{from}");
        let wait = wait.as_millis() as u64;
        assert!(
            (from..=to).any(|at| (at + wait) % 1_000 == 505),
            "{wait} ms from {from} to {to} is not the clock's next second"
        );
    }

    #[gpui::test]
    fn out_of_reach_stops_the_scrub_bar_ticker(cx: &mut gpui::TestAppContext) {
        let (
            Mounted {
                link, shell, scrub, ..
            },
            cx,
        ) = mount_main(cx);
        let entry = Id::from_bytes([10; 16]);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(1, "playing", entry, 10_000),
                },
            ))));
        });
        cx.run_until_parked();

        let player = shell.read_with(cx, |shell, _| shell.player.clone());
        player.update(cx, |player, cx| {
            player.out_of_reach = true;
            cx.notify();
        });
        cx.run_until_parked();

        let before = scrub.read_with(cx, |scrub, _| scrub.renders);
        for _ in 0..4 {
            cx.executor().advance_clock(Duration::from_millis(250));
            cx.run_until_parked();
        }
        assert_eq!(
            scrub.read_with(cx, |scrub, _| scrub.renders),
            before,
            "ScrubBar must not tick while the active player is out of reach"
        );
    }

    #[gpui::test]
    fn lean_back_moves_scrub_bar_inline_and_restores_overlay_on_close(
        cx: &mut gpui::TestAppContext,
    ) {
        let (
            Mounted {
                link,
                shell,
                bar,
                scrub,
                ..
            },
            cx,
        ) = mount_main(cx);
        let entry = Id::from_bytes([11; 16]);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(1, "playing", entry, 10_000),
                },
            ))));
        });
        cx.run_until_parked();
        assert!(!bar.read_with(cx, |bar, _| bar.inline_scrub));

        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| shell.toggle_lean(window, cx));
        });
        cx.run_until_parked();
        assert!(shell.read_with(cx, |shell, _| shell.bar_covered()));
        assert!(bar.read_with(cx, |bar, _| bar.inline_scrub));

        // Closing Lean back emits `LeanEvent::Gone`, clearing `shell.lean` and
        // restoring sibling overlay isolation.
        let lean = shell.read_with(cx, |shell, _| shell.lean.as_ref().map(|(l, _)| l.clone()));
        assert!(lean.is_some(), "Lean back entity is mounted while open");
        if let Some(lean) = lean {
            lean.update(cx, |_, cx| cx.emit(crate::lean::LeanEvent::Gone));
        }
        cx.run_until_parked();
        assert!(
            !shell.read_with(cx, |shell, _| shell.bar_covered()),
            "Lean back must be closed before asserting overlay restoration"
        );
        assert!(!bar.read_with(cx, |bar, _| bar.inline_scrub));

        // Verify ticker isolation resumes once Lean back is gone.
        let settled = (
            shell.read_with(cx, |shell, _| shell.renders),
            bar.read_with(cx, |bar, _| bar.renders),
            scrub.read_with(cx, |scrub, _| scrub.renders),
        );
        cx.executor().advance_clock(Duration::from_millis(1_010));
        cx.run_until_parked();
        assert_eq!(shell.read_with(cx, |shell, _| shell.renders), settled.0);
        assert_eq!(bar.read_with(cx, |bar, _| bar.renders), settled.1);
        assert!(scrub.read_with(cx, |scrub, _| scrub.renders) > settled.2);
    }

    #[gpui::test]
    fn progress_tick_rearms_ticker_even_when_visual_is_unchanged(cx: &mut gpui::TestAppContext) {
        let (Mounted { link, scrub, .. }, cx) = mount_main(cx);
        let entry = Id::from_bytes([12; 16]);
        let mut long = playback_state(1, "playing", entry, 10_000);
        long.duration_ms = Some(600_000);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: long,
                },
            ))));
        });
        cx.run_until_parked();

        let before = scrub.read_with(cx, |scrub, _| scrub.renders);
        // Jump +450 ms inside the same rounded second and snapped fill pixel:
        // ScrubBar should skip the redundant immediate redraw, yet re-arm its
        // ticker so the 10.5 s clock boundary still fires after ~55 ms rather
        // than waiting out the stale 500 ms timer.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Progress(ProgressEvent {
                player_id: None,
                entry_id: QueueEntryId::from(entry),
                position_ms: 10_450,
                playing: true,
            })));
        });
        cx.run_until_parked();
        assert_eq!(
            scrub.read_with(cx, |scrub, _| scrub.renders),
            before,
            "unchanged visual progress tick should skip immediate ScrubBar redraw"
        );

        cx.executor().advance_clock(Duration::from_millis(60));
        cx.run_until_parked();
        assert!(
            scrub.read_with(cx, |scrub, _| scrub.renders) > before,
            "re-armed ticker should fire right after the new 10.5 s clock boundary"
        );
    }

    #[gpui::test]
    fn lean_back_keeps_presses_off_the_hidden_seek_bar_and_volume(cx: &mut gpui::TestAppContext) {
        let (
            Mounted {
                link,
                shell,
                bar,
                scrub,
                ..
            },
            cx,
        ) = mount_main(cx);
        cx.update(|_, cx| {
            crate::remember::set_volume_control(crate::places::VolumeControl::Always, cx);
        });
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(1, "playing", Id::from_bytes([13; 16]), 10_000),
                },
            ))));
        });
        cx.run_until_parked();
        let speaker = bar.read_with(cx, |bar, _| bar.speaker());
        // Whether a press and release at each control's middle took it.
        let presses = |cx: &mut gpui::VisualTestContext| {
            let mut took = [false; 2];
            for (i, took) in took.iter_mut().enumerate() {
                let at = if i == 0 {
                    scrub.read_with(cx, |scrub, _| scrub.track_bounds())
                } else {
                    speaker.read_with(cx, |speaker, _| speaker.slider_held().0)
                };
                assert!(at.is_some(), "control {i} was not drawn");
                let at = at.unwrap_or_default().center();
                cx.simulate_mouse_down(at, MouseButton::Left, gpui::Modifiers::default());
                *took = if i == 0 {
                    scrub.read_with(cx, |scrub, _| scrub.is_held())
                } else {
                    speaker.read_with(cx, |speaker, _| speaker.slider_held().1)
                };
                cx.simulate_mouse_up(at, MouseButton::Left, gpui::Modifiers::default());
                cx.run_until_parked();
            }
            took
        };
        assert_eq!(
            presses(cx),
            [true, true],
            "the bar answers with Lean back closed"
        );

        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| shell.toggle_lean(window, cx));
        });
        cx.run_until_parked();
        assert!(shell.read_with(cx, |shell, _| shell.bar_covered()));
        assert_eq!(
            presses(cx),
            [false, false],
            "Lean back occludes the bar under it"
        );
    }

    #[gpui::test]
    fn scrub_overlay_matches_inline_bar_layout_across_scales_and_widths(
        cx: &mut gpui::TestAppContext,
    ) {
        struct InlineBar(Entity<PlayerBar>);
        impl Render for InlineBar {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .font_family(crate::platform::UI_FONT)
                    .text_size(px(14.))
                    .line_height(gpui::relative(1.4))
                    .child(self.0.clone())
            }
        }

        let entry = Id::from_bytes([12; 16]);
        let emit_playing = |link: &Entity<Link>, cx: &mut gpui::VisualTestContext| {
            link.update(cx, |_, cx| {
                cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                    PlaybackEvent {
                        player_id: None,
                        state: playback_state(1, "playing", entry, 30_000),
                    },
                ))));
            });
            cx.run_until_parked();
        };

        let inline_link = cx.update(crate::link::unlinked);
        let inline_link_for_window = inline_link.clone();
        let (_inline, inline_cx) = cx.add_window_view(|_, cx| {
            let notices = cx.new(|_| Notices::default());
            let player = cx.new(|cx| Player::new(&inline_link_for_window, notices.clone(), cx));
            let places = cx.new(|cx| {
                crate::places::Places::new(&inline_link_for_window, player.clone(), notices, cx)
            });
            InlineBar(cx.new(|cx| PlayerBar::new(inline_link_for_window, player, places, cx)))
        });
        emit_playing(&inline_link, inline_cx);

        let mut inline_rects = Vec::new();
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            inline_cx.simulate_scale_factor_change(scale);
            for width in [860., 1004., 1440.] {
                inline_cx.simulate_window_resize(
                    inline_cx.window_handle(),
                    gpui::size(px(width), px(700.)),
                );
                assert!(inline_cx.refresh().is_ok());
                inline_rects.push((
                    scale,
                    width,
                    inline_cx.debug_bounds("bar-scrub"),
                    inline_cx.debug_bounds("bar-seek"),
                    inline_cx.debug_bounds("bar-seek-track"),
                    inline_cx.debug_bounds("bar-transport"),
                ));
            }
        }

        let assert_same_bounds = |label: &str,
                                  scale: f32,
                                  width: f32,
                                  a: Option<Bounds<Pixels>>,
                                  b: Option<Bounds<Pixels>>| {
            assert!(
                a.is_some() && b.is_some(),
                "{label} missing bounds at scale={scale} width={width}: {a:?} vs {b:?}"
            );
            let (a, b) = (a.unwrap_or_default(), b.unwrap_or_default());
            let diff = (f32::from(a.origin.x) - f32::from(b.origin.x))
                .abs()
                .max((f32::from(a.origin.y) - f32::from(b.origin.y)).abs())
                .max((f32::from(a.size.width) - f32::from(b.size.width)).abs())
                .max((f32::from(a.size.height) - f32::from(b.size.height)).abs());
            assert!(
                diff < 1e-3,
                "{label} bounds drifted by {diff} px at scale={scale} width={width}: \
                     overlay={a:?} inline={b:?}"
            );
        };

        let (Mounted { link, shell, .. }, main_cx) = mount_main(cx);
        emit_playing(&link, main_cx);
        for (scale, width, inline_scrub, inline_seek, inline_track, inline_transport) in
            inline_rects
        {
            main_cx.simulate_scale_factor_change(scale);
            main_cx
                .simulate_window_resize(main_cx.window_handle(), gpui::size(px(width), px(700.)));
            assert!(main_cx.refresh().is_ok());
            assert_same_bounds(
                "bar-scrub",
                scale,
                width,
                main_cx.debug_bounds("bar-scrub"),
                inline_scrub,
            );
            assert_same_bounds(
                "bar-seek",
                scale,
                width,
                main_cx.debug_bounds("bar-seek"),
                inline_seek,
            );
            assert_same_bounds(
                "bar-seek-track",
                scale,
                width,
                main_cx.debug_bounds("bar-seek-track"),
                inline_track,
            );
            assert_same_bounds(
                "bar-transport",
                scale,
                width,
                main_cx.debug_bounds("bar-transport"),
                inline_transport,
            );
        }

        // Verify scrub_overlay's upper spacer never intercepts clicks on the
        // transport Play button underneath it.
        let transport = main_cx
            .debug_bounds("bar-transport")
            .unwrap_or_else(|| unreachable!("bar-transport bounds recorded"));
        let play_center = gpui::point(transport.center().x, transport.top() + px(17.));
        assert!(shell.read_with(main_cx, |shell, cx| {
            shell.notices.read(cx).shown().is_none()
        }));
        main_cx.simulate_click(play_center, gpui::Modifiers::default());
        main_cx.run_until_parked();
        assert!(
            shell.read_with(main_cx, |shell, cx| shell
                .notices
                .read(cx)
                .shown()
                .is_some()),
            "clicking Play passes through scrub_overlay to PlayerBar"
        );
    }

    #[gpui::test]
    fn buffering_wakes_scrub_bar_before_waking_player_bar(cx: &mut gpui::TestAppContext) {
        let (
            Mounted {
                link,
                shell,
                bar,
                scrub,
                ..
            },
            cx,
        ) = mount_main(cx);
        let entry = Id::from_bytes([9; 16]);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(1, "buffering", entry, 0),
                },
            ))));
        });
        cx.run_until_parked();

        let before = (
            shell.read_with(cx, |shell, _| shell.renders),
            bar.read_with(cx, |bar, _| bar.renders),
            scrub.read_with(cx, |scrub, _| scrub.renders),
        );
        cx.executor().advance_clock(crate::player::BUFFER_QUIET);
        cx.run_until_parked();
        let after_quiet = (
            shell.read_with(cx, |shell, _| shell.renders),
            bar.read_with(cx, |bar, _| bar.renders),
            scrub.read_with(cx, |scrub, _| scrub.renders),
        );
        assert_eq!(
            after_quiet.0, before.0,
            "Shell stays cached at BUFFER_QUIET"
        );
        assert_eq!(
            after_quiet.1, before.1,
            "PlayerBar stays cached at BUFFER_QUIET"
        );
        assert!(after_quiet.2 > before.2, "ScrubBar wakes at BUFFER_QUIET");

        cx.executor()
            .advance_clock(crate::player::BUFFER_SAY.saturating_sub(crate::player::BUFFER_QUIET));
        cx.run_until_parked();
        assert!(
            bar.read_with(cx, |bar, _| bar.renders) > after_quiet.1,
            "PlayerBar wakes at BUFFER_SAY to display buffering source"
        );
    }

    #[gpui::test]
    fn carry_completion_keeps_scrub_bar_visible_on_every_frame(cx: &mut gpui::TestAppContext) {
        let (
            Mounted {
                link,
                shell,
                bar,
                scrub,
                ..
            },
            cx,
        ) = mount_main(cx);
        let entry = Id::from_bytes([15; 16]);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(1, "playing", entry, 30_000),
                },
            ))));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("bar-scrub").is_some());

        let box_bounds = gpui::Bounds::new(
            gpui::point(px(24.), px(96.)),
            gpui::size(px(120.), px(120.)),
        );
        let now = Instant::now();
        shell.update(cx, |shell, cx| {
            shell.carry = Some(Carry {
                image: None,
                ground: (gpui::Hsla::default(), gpui::Hsla::default()),
                from: box_bounds,
                radius: (8., 8.),
                round: (false, false),
                shadow: (0., 0.),
                to_image: None,
                target: Target::Nowhere,
                phase: Phase::Flying {
                    to: box_bounds,
                    start: now,
                },
                back: false,
                hidden: Vec::new(),
                started: now,
                frames: Vec::new(),
            });
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert!(shell.read_with(cx, |shell, _| shell.bar_covered()));
        assert!(bar.read_with(cx, |bar, _| bar.inline_scrub));
        assert!(
            cx.debug_bounds("bar-scrub").is_some(),
            "bar-scrub stays visible inline during cover flight"
        );

        // Transition carry to Holding with arrival settled so the next
        // Shell::render calls finish_carry() mid-frame and flips inline_scrub
        // back to false on that exact frame.
        shell.update(cx, |shell, cx| {
            shell.arrival.ready = Some(now - Duration::from_secs(5));
            if let Some(carry) = &mut shell.carry {
                carry.phase = Phase::Holding { to: box_bounds };
            }
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert!(
            !shell.read_with(cx, |shell, _| shell.bar_covered()),
            "finish_carry cleared carry inside Shell::render"
        );
        assert!(
            !bar.read_with(cx, |bar, _| bar.inline_scrub),
            "PlayerBar switched back to overlay placeholder on the finishing frame"
        );
        assert!(
            cx.debug_bounds("bar-scrub").is_some(),
            "bar-scrub must not blank on the frame carry finishes"
        );

        cx.run_until_parked();
        let settled = (
            shell.read_with(cx, |shell, _| shell.renders),
            bar.read_with(cx, |bar, _| bar.renders),
            scrub.read_with(cx, |scrub, _| scrub.renders),
        );
        cx.executor().advance_clock(Duration::from_millis(1_010));
        cx.run_until_parked();
        assert_eq!(shell.read_with(cx, |shell, _| shell.renders), settled.0);
        assert_eq!(bar.read_with(cx, |bar, _| bar.renders), settled.1);
        assert!(scrub.read_with(cx, |scrub, _| scrub.renders) > settled.2);
    }

    #[gpui::test]
    fn keyboard_tab_traversal_space_isolation_search_and_scroll_work_on_main_window(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, PlatformInput};

        let (Mounted { shell, link, .. }, cx) = mount_main(cx);
        let player = shell.read_with(cx, |s, _| s.player.clone());
        let entry = Id::from_bytes([19; 16]);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(1, "playing", entry, 30_000),
                },
            ))));
        });
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();

        let press = |cx: &mut gpui::VisualTestContext, spec: &'static str| {
            let keystroke =
                Keystroke::parse(spec).unwrap_or_else(|e| unreachable!("bad key {spec}: {e}"));
            cx.update(|window, cx| {
                let _ = window.dispatch_event(
                    PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: keystroke.clone(),
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                );
                let _ = window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
            });
            assert!(cx.refresh().is_ok());
            cx.run_until_parked();
        };

        let root = shell.read_with(cx, |s, _| s.focus.clone());
        cx.update(|window, cx| {
            window.activate_window();
            window.focus(&root, cx);
        });
        assert!(cx.refresh().is_ok());

        // Tab moves focus across distinct title-bar, search, and player-bar stops,
        // and Shift+Tab steps back.
        let mut unique = Vec::new();
        for _ in 0..8 {
            press(cx, "tab");
            if let Some(f) = cx.update(|window, cx| window.focused(cx))
                && !unique.contains(&f)
            {
                unique.push(f);
            }
        }
        assert!(
            unique.len() >= 5,
            "Tab should reach multiple controls across chrome and player bar (got {})",
            unique.len()
        );
        let last = cx.update(|window, cx| window.focused(cx));
        press(cx, "shift-tab");
        assert_ne!(cx.update(|window, cx| window.focused(cx)), last);

        // Verify focus_visible ring paints inside cached Shell on keyboard Tab.
        cx.update(|window, cx| window.focus(&root, cx));
        press(cx, "tab"); // Library tab (definitely uses theme::focus_ring())
        let (has_ring, kb, shadows) = cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let ring = gpui::Hsla::from(crate::theme::focus_ring());
            let shadows: Vec<_> = window
                .rendered_scene()
                .shadows
                .iter()
                .map(|s| s.color)
                .collect();
            let found = shadows.contains(&ring);
            (found, window.last_input_was_keyboard(), shadows)
        });
        assert!(
            has_ring,
            "focus_visible ring must paint in cached Shell (kb={kb}, shadows={shadows:?})"
        );

        // Space on a focused nav tab activates that tab and does NOT toggle Play/Pause.
        // On platforms without a system menu bar, the title bar renders the Menu
        // disclosure button before Today -> Library -> Playlists -> History.
        cx.update(|window, cx| window.focus(&root, cx));
        let to_history = 4 + usize::from(!crate::platform::CHROME.menu_bar);
        for _ in 0..to_history {
            press(cx, "tab");
        }
        assert!(
            player.read_with(cx, |p, _| p.advancing()),
            "track starts playing"
        );
        press(cx, "space");
        assert!(
            shell.read_with(cx, |s, _| matches!(s.pages.current(), Page::History(_))),
            "Space activated focused History tab"
        );
        assert!(
            player.read_with(cx, |p, _| p.advancing()),
            "Space on a focused tab must not toggle Play/Pause"
        );

        // Escape returns focus from child control to shell.focus.
        press(cx, "escape");
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone())
        );

        // Existing Find shortcut focuses Search and Escape restores shell.focus.
        cx.dispatch_action(crate::frame::Find);
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| shell.read(cx).search.read(cx).focused(window, cx)),
            "Find action focuses Search field"
        );
        press(cx, "escape");
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone())
        );

        // B1: Clicking a focusable button after keyboard traversal returns focus
        // to shell.focus instead of leaving focus on a control.
        press(cx, "tab");
        assert_ne!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone())
        );
        let tab_bounds = cx
            .debug_bounds("tab-Library")
            .unwrap_or_else(|| unreachable!("tab-Library rendered"));
        cx.simulate_click(tab_bounds.center(), gpui::Modifiers::none());
        assert!(cx.refresh().is_ok());
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone()),
            "pointer click on button must keep focus at shell root"
        );

        // Clicking empty page space inside tab_group(2, ...) must NOT steal
        // focus from shell.focus, and Space must still toggle playback.
        cx.simulate_click(point(px(300.), px(260.)), gpui::Modifiers::none());
        assert!(cx.refresh().is_ok());
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone()),
            "clicking empty page space must keep focus at shell root"
        );

        // Focusing Playback position (ScrubBar, 4 Shift+Tabs from root past
        // lean-back, up-next, and speaker) stays inside Shell's shortcut and
        // focus-recovery path: Find opens Search, and losing seekability
        // recovers focus directly to shell.focus.
        for _ in 0..4 {
            press(cx, "shift-tab");
        }
        assert_ne!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone()),
            "Shift+Tab reached Playback position in scrub_overlay"
        );
        cx.dispatch_action(crate::frame::Find);
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| shell.read(cx).search.read(cx).focused(window, cx)),
            "Find must work while Playback position (ScrubBar) is focused"
        );
        press(cx, "escape");
        for _ in 0..4 {
            press(cx, "shift-tab");
        }
        let scrub_focus = cx.update(|window, cx| window.focused(cx));
        assert_ne!(scrub_focus, Some(root.clone()));
        let mut empty_state = playback_state(2, "stopped", entry, 0);
        empty_state.entry_id = None;
        empty_state.duration_ms = None;
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: empty_state,
                },
            ))));
        });
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone()),
            "stopping playback while Playback position is focused recovers to shell.focus"
        );
        // Restore playing state (with a track so Lean back renders its full foot controls).
        let mut with_track = playback_state(3, "playing", entry, 30_000);
        with_track.track = Some(
            serde_json::from_value(serde_json::json!({
                "trackId": TrackId::from(entry),
                "recordingId": RecordingId::from(entry),
                "title": "Track",
                "artist": "Artist",
                "loved": false
            }))
            .unwrap_or_else(|err| unreachable!("track summary parses: {err}")),
        );
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: with_track,
                },
            ))));
        });
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
        cx.update(|window, cx| window.focus(&root, cx));

        // B2: Opening Up next, tabbing to Close Up next and activating it with
        // Enter unmounts the focused control; on_focus_lost restores shell.focus
        // so keyboard traversal keeps working immediately.
        cx.dispatch_action(crate::frame::ToggleUpNext);
        assert!(cx.refresh().is_ok());
        assert!(player.read_with(cx, |p, _| p.open));
        // Search ends the title bar's tab order. This empty Library has no
        // stops before the card. Activating every stop would retrace history.
        cx.dispatch_action(crate::frame::Find);
        press(cx, "tab");
        assert_ne!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone())
        );
        press(cx, "enter");
        assert!(
            !player.read_with(cx, |p, _| p.open),
            "Tab+Enter closed Up next via Close button"
        );
        // Finish Up next's slide-out animation so its Close button unmounts.
        shell.update(cx, |s, cx| {
            if let Some(card) = &mut s.card {
                card.closing = Some(Instant::now() - Duration::from_secs(5));
            }
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone()),
            "closing Up next restores focus when focused Close button unmounts"
        );
        press(cx, "tab");
        assert_ne!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone()),
            "Tab works immediately after focus-loss recovery"
        );

        // B5: Opening Lean back dismisses any open Search dropdown, moves focus
        // into the dialog, and traps Tab inside it.
        cx.dispatch_action(crate::frame::Find);
        assert!(cx.refresh().is_ok());
        cx.simulate_input("harbour");
        cx.run_until_parked();
        assert!(
            shell.read_with(cx, |s, cx| s.search.read(cx).is_open()),
            "typing in Search opens its dropdown before opening Lean back"
        );
        cx.dispatch_action(crate::frame::LeanBack);
        assert!(cx.refresh().is_ok());
        assert!(
            !shell.read_with(cx, |s, cx| s.search.read(cx).is_open()),
            "opening Lean back must dismiss open Search results"
        );
        let lean_focus = shell.read_with(cx, |s, cx| {
            s.lean
                .as_ref()
                .map(|(l, _)| l.read(cx).focus.clone())
                .unwrap_or_else(|| unreachable!("Lean back opened"))
        });
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(lean_focus.clone()),
            "opening Lean back moves focus into the dialog"
        );
        let mut lean_stops = Vec::new();
        for _ in 0..8 {
            press(cx, "tab");
            let focused = cx.update(|window, cx| {
                assert!(
                    lean_focus.contains_focused(window, cx),
                    "Tab must stay trapped inside Lean back while open"
                );
                window.focused(cx)
            });
            if let Some(f) = focused
                && f != lean_focus
                && !lean_stops.contains(&f)
            {
                lean_stops.push(f);
            }
        }
        assert!(
            lean_stops.len() >= 2,
            "Tab inside Lean back must visit multiple dialog controls (got {})",
            lean_stops.len()
        );
        // Attempting to pull focus outside Lean back while it is open (including
        // focusing Search directly without Cmd+F) snaps back into Lean back.
        let search = shell.read_with(cx, |s, _| s.search.clone());
        cx.update(|window, cx| {
            search.update(cx, |s, cx| s.find(window, cx));
        });
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| lean_focus.contains_focused(window, cx)),
            "focusing Search without leaving Lean back must snap back into Lean back"
        );
        cx.update(|window, cx| window.focus(&root, cx));
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| lean_focus.contains_focused(window, cx)),
            "focus must not escape Lean back while modal is open"
        );
        // Even during Lean back's closing fade (`Stage::Leaving`), focus and Tab
        // stay confined inside the modal until it is actually dismissed.
        shell.update(cx, |s, cx| {
            if let Some((lean, _)) = &s.lean {
                lean.update(cx, |lean, _| lean.start_leaving());
            }
        });
        assert!(
            shell.read_with(cx, |s, cx| {
                s.lean.as_ref().is_some_and(|(l, _)| l.read(cx).leaving())
            }),
            "Lean back must be in Stage::Leaving for fade confinement check"
        );
        cx.update(|window, cx| {
            search.update(cx, |s, cx| s.find(window, cx));
        });
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| lean_focus.contains_focused(window, cx)),
            "focus must stay inside Lean back during Stage::Leaving"
        );
        press(cx, "tab");
        assert!(
            cx.update(|window, cx| lean_focus.contains_focused(window, cx)),
            "Tab must stay trapped inside Lean back during Stage::Leaving"
        );
        // Deactivating the window, moving focus to a background control while
        // inactive, and reactivating (or receiving a key) must still confine
        // focus inside Lean back instead of activating the background control.
        let bg_stop = unique
            .first()
            .cloned()
            .unwrap_or_else(|| unreachable!("at least one background tab stop"));
        let other = cx
            .update(|_, cx| {
                cx.open_window(gpui::WindowOptions::default(), |window, cx| {
                    window.activate_window();
                    cx.new(|_| gpui::Empty)
                })
            })
            .unwrap_or_else(|e| unreachable!("open inactive helper window: {e}"));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            !cx.update(|window, _| window.is_window_active()),
            "main window should be inactive after focusing helper window"
        );
        cx.update(|window, cx| window.focus(&bg_stop, cx));
        assert!(cx.refresh().is_ok());
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| {
                window.is_window_active() && lean_focus.contains_focused(window, cx)
            }),
            "reactivating window must pull stray background focus back into Lean back"
        );
        // Even if a key arrives before reactivation while focus escaped to a
        // background button OR a background text field with bound keybindings
        // (such as Search's Enter/Backspace), the keystroke interceptor blocks
        // both keybindings and handlers and snaps focus back into Lean back.
        cx.update(|_, cx| crate::input::bind_keys(cx));
        assert!(
            cx.update(|_, cx| { other.update(cx, |_, window, _| window.activate_window()) })
                .is_ok()
        );
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        cx.update(|window, cx| window.focus(&bg_stop, cx));
        assert!(cx.refresh().is_ok());
        press(cx, "enter");
        assert!(
            cx.update(|window, cx| lean_focus.contains_focused(window, cx)),
            "key press on stray background button must snap back into Lean back"
        );
        // Repeat against Search's Input field (which binds Enter/Escape as
        // GPUI actions dispatched before capture_key_down). Without the
        // keystroke interceptor, bound Escape would run SearchBox::close and
        // focus `root` outside Lean back instead of snapping into Lean back.
        let search_events = Rc::new(std::cell::Cell::new(0usize));
        let search_seen = Rc::clone(&search_events);
        cx.update(|window, cx| {
            cx.subscribe(&search, move |_, _: &crate::search::SearchEvent, _| {
                search_seen.set(search_seen.get() + 1);
            })
            .detach();
            search.update(cx, |s, cx| s.find(window, cx));
        });
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| search.read(cx).focused(window, cx)),
            "Search takes stray focus while window is inactive"
        );
        press(cx, "escape");
        assert!(
            cx.update(|window, cx| lean_focus.contains_focused(window, cx)),
            "bound Escape on stray background Search field must snap back into Lean back"
        );
        cx.update(|window, cx| search.update(cx, |s, cx| s.find(window, cx)));
        assert!(cx.refresh().is_ok());
        press(cx, "enter");
        assert!(
            cx.update(|window, cx| lean_focus.contains_focused(window, cx)),
            "bound Enter on stray background Search field must snap back into Lean back"
        );
        assert_eq!(
            search_events.get(),
            0,
            "stray Enter on Search behind Lean back must not activate Search"
        );
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        // Find dismisses Lean back immediately (clearing modal state) and moves
        // focus cleanly to Search regardless of Reduce Motion.
        cx.dispatch_action(crate::frame::Find);
        assert!(cx.refresh().is_ok());
        assert!(
            shell.read_with(cx, |s, _| s.lean.is_none()),
            "Find immediately dismisses Lean back"
        );
        assert!(
            cx.update(|window, cx| shell.read(cx).search.read(cx).focused(window, cx)),
            "Find moves focus to Search after dismissing Lean back"
        );
        press(cx, "escape");
        assert!(cx.refresh().is_ok());
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root.clone()),
            "Escape leaves Search and returns focus to shell root"
        );

        // OverlayHost mutual exclusion and navigation cleanup in Shell:
        // 1. Tab stays trapped inside a blocking popover, and Escape still closes it.
        shell.update(cx, |s, cx| s.go(crate::stage::Tab::Library, cx));
        let wall = shell.read_with(cx, |s, _| s.wall.clone());
        let seeded_net = wall.update(cx, |w, cx| w.seed_for_overlay_test(cx));
        link.update(cx, |link, cx| {
            link.state = crate::link::State::Connected(seeded_net);
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        cx.update(|window, cx| {
            wall.update(cx, |w, cx| {
                w.open_index(
                    ritornel_ui::OverlayAnchor::Point(gpui::point(px(100.), px(120.))),
                    window,
                    cx,
                );
            });
        });
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("index-panel").is_some(),
            "letter index panel must be rendered"
        );
        for _ in 0..3 {
            press(cx, "tab");
            assert!(
                cx.update(|window, cx| ritornel_ui::OverlayHost::owns_focus(window, cx)),
                "Tab must stay trapped inside blocking popover focus scope"
            );
        }
        press(cx, "escape");
        assert!(cx.refresh().is_ok());
        assert!(
            !cx.update(|window, cx| ritornel_ui::OverlayHost::is_active("wall-index", window, cx)),
            "Escape after Tab inside blocking popover must still close it"
        );
        assert!(cx.debug_bounds("index-panel").is_none());

        // 2. Cmd+F (Find) closes an open Wall letter index.
        cx.update(|window, cx| {
            wall.update(cx, |w, cx| {
                w.open_index(
                    ritornel_ui::OverlayAnchor::Point(gpui::point(px(100.), px(120.))),
                    window,
                    cx,
                );
            });
        });
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("index-panel").is_some(),
            "letter index panel must be rendered before Find"
        );
        assert!(
            cx.update(|window, cx| ritornel_ui::OverlayHost::is_active("wall-index", window, cx)),
            "wall-index must be registered with OverlayHost"
        );
        cx.dispatch_action(crate::frame::Find);
        assert!(cx.refresh().is_ok());
        assert!(
            !cx.update(|window, cx| ritornel_ui::OverlayHost::is_active("wall-index", window, cx)),
            "Find must close open Wall letter index"
        );
        assert!(
            cx.debug_bounds("index-panel").is_none(),
            "letter index panel must disappear on Find"
        );
        press(cx, "escape");
        assert!(cx.refresh().is_ok());

        // 3. Switching tabs dismisses an open Wall letter index without leaving
        //    stale Escape interception behind.
        cx.update(|window, cx| {
            wall.update(cx, |w, cx| {
                w.open_index(
                    ritornel_ui::OverlayAnchor::Point(gpui::point(px(100.), px(120.))),
                    window,
                    cx,
                );
            });
        });
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("index-panel").is_some());
        shell.update(cx, |s, cx| s.go(crate::stage::Tab::History, cx));
        assert!(cx.refresh().is_ok());
        assert!(
            !cx.update(|window, cx| ritornel_ui::OverlayHost::is_active("wall-index", window, cx)),
            "tab navigation must dismiss open Wall letter index"
        );
        assert!(
            cx.debug_bounds("index-panel").is_none(),
            "letter index panel must not remain drawn after tab switch"
        );
    }

    #[gpui::test]
    fn switching_tabs_while_composing_in_filter_search_discards_ime(cx: &mut gpui::TestAppContext) {
        let (Mounted { shell, .. }, cx) = mount_main(cx);
        shell.update(cx, |s, cx| {
            s.go(Tab::Library, cx);
            s.leaving = None;
        });
        let wall = shell.read_with(cx, |s, _| s.wall.clone());
        wall.update_in(cx, |w, window, cx| {
            w.compose_filter_search_for_test("やまだ", window, cx);
        });
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| wall.read(cx).filter_typing(window, cx)),
            "filter search field must hold focus while composing"
        );
        let _ = crate::platform::take_discard_marked_text_count();

        let playlists_tab = cx
            .debug_bounds("tab-Playlists")
            .unwrap_or_else(|| unreachable!("Playlists tab rendered"));
        cx.simulate_click(playlists_tab.center(), gpui::Modifiers::none());
        cx.run_until_parked();

        assert!(
            crate::platform::take_discard_marked_text_count() >= 1,
            "clicking another tab while composing in filter search must discard the OS IME session"
        );
        assert!(
            shell.read_with(cx, |s, _| matches!(
                s.pages.current(),
                Page::NotBuilt(Tab::Playlists)
            )),
            "tab click switched to Playlists"
        );
    }

    #[gpui::test]
    fn switching_to_a_library_on_an_older_hub_asks_it_for_no_history(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::history::tests::{descriptor_with_contract, gated_hub, is_idle};
        use ritornel_contract::{Id, ServerRole};

        cx.executor().allow_parking();
        let (Mounted { shell, link, .. }, cx) = mount_main(cx);
        let library = |id: u8| Id::from_bytes([id; 16]).into();
        let hub = |contract: u32, id: u8| {
            let descriptor = descriptor_with_contract(ServerRole::Hub, contract, None);
            let (net, asked) = gated_hub(Vec::new(), Some(descriptor));
            (Arc::new(net.with_library_id(library(id))), asked)
        };
        let (supported, asked) = hub(ritornel_contract::CONTRACT_VERSION, 0xa);
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(supported)));
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        cx.run_until_parked();
        let history = |asked: &crate::history::tests::AskedCalls| {
            let asked = asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let methods = asked.iter().map(|(method, _)| method.clone());
            methods
                .filter(|m| m.starts_with("history."))
                .collect::<Vec<_>>()
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while history(&asked).is_empty() {
            assert!(Instant::now() < deadline, "the first hub was never asked");
            cx.run_until_parked();
        }

        let (older, asked) = hub(19, 0xb);
        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(older)));
        assert!(
            shell.read_with(cx, |s, _| matches!(s.pages.current(), Page::Library { .. })),
            "another library resets navigation"
        );
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        shell.update_in(cx, |s, window, cx| s.travel(Next, window, cx));
        cx.run_until_parked();
        let page = shell.read_with(cx, |s, _| s.history.clone());
        assert!(is_idle(&page, cx));
        assert_eq!(history(&asked), Vec::<String>::new());
    }

    /// Puts History at `top`, as going back to a visit left there does.
    fn scroll_history(history: &mut HistoryPage, top: f32, cx: &mut Context<HistoryPage>) {
        let visit = HistoryVisit {
            top,
            ..history.visit(cx)
        };
        history.restore(&visit, cx);
    }

    #[gpui::test]
    fn history_visits_preserve_when_lens_expansion_and_scroll(cx: &mut gpui::TestAppContext) {
        use crate::history::{ExpandedLists, HistoryLens};

        let (Mounted { shell, .. }, cx) = mount_main(cx);
        let history = shell.read_with(cx, |s, _| s.history.clone());
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        let visit = |cx: &mut gpui::VisualTestContext| {
            shell.read_with(cx, |s, _| match s.pages.current() {
                Page::History(v) => Some(v.clone()),
                _ => None,
            })
        };
        assert_eq!(visit(cx), Some(HistoryVisit::default()));

        // Drive real HistoryPage transitions so shell visits and page state stay in sync.
        history.update(cx, |h, cx| {
            h.set_lens(HistoryLens::MostDays, cx);
            h.toggle_expand(crate::history::ListKind::Artists, cx);
            scroll_history(h, 240., cx);
            h.choose_when(HistoryWhen::Year(2013), cx);
        });
        assert_eq!(visit(cx).map(|v| v.when), Some(HistoryWhen::Year(2013)));
        assert_eq!(visit(cx).map(|v| v.lens), Some(HistoryLens::MostDays));
        assert_eq!(
            visit(cx).map(|v| v.expanded),
            Some(ExpandedLists::default())
        );

        history.update(cx, |h, cx| {
            scroll_history(h, 90., cx);
            h.choose_when(HistoryWhen::Year(2014), cx);
        });
        assert_eq!(visit(cx).map(|v| v.when), Some(HistoryWhen::Year(2014)));

        let Some(nov_2014) = crate::history::HistoryWhen::month(2014, 11) else {
            unreachable!("valid month");
        };
        history.update(cx, |h, cx| {
            scroll_history(h, 45., cx);
            h.choose_when(nov_2014, cx);
        });
        assert_eq!(visit(cx).map(|v| v.when), Some(nov_2014));

        // Clicking History tab from a month navigates to All time and keeps the current lens.
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(HistoryWhen::AllTime));
        assert_eq!(visit(cx).map(|v| v.lens), Some(HistoryLens::MostDays));

        // Back retraces 2014-11 -> 2014 (scroll 45) -> 2013 (scroll 90) -> All time.
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(nov_2014));
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(HistoryWhen::Year(2014)));
        assert_eq!(visit(cx).map(|v| v.top), Some(45.));
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(HistoryWhen::Year(2013)));
        assert_eq!(visit(cx).map(|v| v.top), Some(90.));
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(HistoryWhen::AllTime));
        assert_eq!(visit(cx).map(|v| v.lens), Some(HistoryLens::MostDays));
        assert_eq!(
            visit(cx).map(|v| v.expanded.artists),
            Some(true),
            "expansion must survive Back"
        );
        assert_eq!(visit(cx).map(|v| v.top), Some(240.));

        // Forward moves back into 2013 -> 2014 -> 2014-11.
        shell.update_in(cx, |s, window, cx| s.travel(Next, window, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(HistoryWhen::Year(2013)));
        shell.update_in(cx, |s, window, cx| s.travel(Next, window, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(HistoryWhen::Year(2014)));
        shell.update_in(cx, |s, window, cx| s.travel(Next, window, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(nov_2014));
    }

    #[gpui::test]
    fn returning_to_history_preserves_visit_and_repeat_click_resets_without_duplicating(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::history::HistoryLens;

        let (Mounted { shell, .. }, cx) = mount_main(cx);
        let history = shell.read_with(cx, |s, _| s.history.clone());
        let visit = |cx: &mut gpui::VisualTestContext| {
            shell.read_with(cx, |s, _| match s.pages.current() {
                Page::History(v) => Some(v.clone()),
                _ => None,
            })
        };

        // Open History, pick a year, change lens, expand Albums, and scroll to 180.
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        history.update(cx, |h, cx| {
            h.choose_when(HistoryWhen::Year(2016), cx);
            h.set_lens(HistoryLens::MostDays, cx);
            h.toggle_expand(crate::history::ListKind::Albums, cx);
            scroll_history(h, 180., cx);
        });

        // Switch to Library, then return to History: must restore 2016 with lens/expansion/scroll.
        shell.update(cx, |s, cx| s.go(Tab::Library, cx));
        assert!(shell.read_with(cx, |s, _| matches!(s.pages.current(), Page::Library { .. })));
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        assert_eq!(
            visit(cx).map(|v| (v.when, v.lens, v.expanded.albums, v.top)),
            Some((HistoryWhen::Year(2016), HistoryLens::MostDays, true, 180.))
        );

        // Click History again while already on History: resets to All time at top, keeping lens.
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        assert_eq!(
            visit(cx).map(|v| (v.when, v.lens, v.expanded.albums, v.top)),
            Some((HistoryWhen::AllTime, HistoryLens::MostDays, false, 0.))
        );

        // Clicking History a second time at the exact start must be a no-op:
        // no fade starts, Forward stack is untouched, and no duplicate visit is pushed.
        shell.update(cx, |s, _| s.ebbing = None);
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        assert!(
            shell.read_with(cx, |s, _| s.ebbing.is_none()),
            "repeat click at exact start must not replay a fade or navigate"
        );
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(
            visit(cx).map(|v| (v.when, v.lens, v.expanded.albums, v.top)),
            Some((HistoryWhen::Year(2016), HistoryLens::MostDays, true, 180.))
        );

        // Forward returns to the All time reset.
        shell.update_in(cx, |s, window, cx| s.travel(Next, window, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(HistoryWhen::AllTime));

        // At All time when ONLY scrolled (nothing expanded), a repeat click must still
        // reset to the top as a Back-able navigation.
        history.update(cx, |h, cx| scroll_history(h, 180., cx));
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        assert_eq!(
            visit(cx).map(|v| (v.when, v.expanded, v.top)),
            Some((
                HistoryWhen::AllTime,
                crate::history::ExpandedLists::default(),
                0.
            ))
        );
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(
            visit(cx).map(|v| (v.when, v.expanded, v.top)),
            Some((
                HistoryWhen::AllTime,
                crate::history::ExpandedLists::default(),
                180.
            ))
        );
        shell.update_in(cx, |s, window, cx| s.travel(Next, window, cx));

        // At All time, scrolled to 180 with Artists expanded -> click History ->
        // resets to All time at top with nothing expanded; Back restores scrolled & expanded.
        history.update(cx, |h, cx| {
            h.toggle_expand(crate::history::ListKind::Artists, cx);
            scroll_history(h, 180., cx);
        });
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        assert_eq!(
            visit(cx).map(|v| (v.when, v.lens, v.expanded.artists, v.top)),
            Some((HistoryWhen::AllTime, HistoryLens::MostDays, false, 0.))
        );
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(
            visit(cx).map(|v| (v.when, v.lens, v.expanded.artists, v.top)),
            Some((HistoryWhen::AllTime, HistoryLens::MostDays, true, 180.))
        );

        // Also at All time top 0 with ONLY an expanded list -> repeat click still collapses it.
        history.update(cx, |h, cx| scroll_history(h, 0., cx));
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        assert_eq!(
            visit(cx).map(|v| (v.when, v.lens, v.expanded.artists, v.top)),
            Some((HistoryWhen::AllTime, HistoryLens::MostDays, false, 0.))
        );
        // Now Back to All time (expanded), Forward back to exact start, and verify exact-start
        // click leaves Forward intact when we step Back once more.
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(
            visit(cx).map(|v| (v.when, v.expanded.artists)),
            Some((HistoryWhen::AllTime, true))
        );
        // Go to a year, Back to exact start (so Forward is populated), then click History again.
        shell.update_in(cx, |s, window, cx| s.travel(Next, window, cx));
        history.update(cx, |h, cx| h.choose_when(HistoryWhen::Year(2015), cx));
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert!(shell.read_with(cx, |s, _| s.pages.can_move(Next)));
        let told = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = std::rc::Rc::clone(&told);
        let _watching =
            cx.update(|_, cx| cx.observe(&history, move |_, _| counted.set(counted.get() + 1)));
        shell.update(cx, |s, _| {
            s.ebbing = None;
            s.move_frames.clear();
        });
        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        assert_eq!(
            told.get(),
            0,
            "clicking History at exact start must not re-restore History"
        );
        assert!(
            shell.read_with(cx, |s, _| s.ebbing.is_none()
                && s.move_frames.is_empty()
                && s.pages.can_move(Next)),
            "clicking History at exact start must neither transition nor clear Forward"
        );
    }

    #[gpui::test]
    fn scrolling_across_ten_days_pushes_no_new_back_entries(cx: &mut gpui::TestAppContext) {
        let (Mounted { shell, .. }, cx) = mount_main(cx);
        let history = shell.read_with(cx, |s, _| s.history.clone());
        let visit = |cx: &mut gpui::VisualTestContext| {
            shell.read_with(cx, |s, _| match s.pages.current() {
                Page::History(v) => Some(v.clone()),
                _ => None,
            })
        };

        let Some(nov_2024) = HistoryWhen::month(2024, 11) else {
            unreachable!("valid month");
        };
        let Some(day1) = HistoryWhen::parse_scripted("2024-11-01") else {
            unreachable!("valid day");
        };
        let Some(day11) = HistoryWhen::parse_scripted("2024-11-11") else {
            unreachable!("valid day");
        };

        shell.update(cx, |s, cx| s.go(Tab::History, cx));
        history.update(cx, |h, cx| h.choose_when(nov_2024, cx));
        history.update(cx, |h, cx| h.choose_when(day1, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(day1));

        // Scrolling continuously across 10 days updates `when` in place and emits
        // HistoryEvent::Sync for each day without pushing a single Back entry.
        for day in 2..=11u32 {
            let Some(next_day) = HistoryWhen::parse_scripted(&format!("2024-11-{day:02}")) else {
                unreachable!("valid day");
            };
            history.update(cx, |h, cx| {
                h.when = next_day;
                let mut synced = h.visit(cx);
                synced.top = f32::from(day as u16) * 120.;
                cx.emit(HistoryEvent::Sync(synced));
            });
        }
        assert_eq!(visit(cx).map(|v| v.when), Some(day11));

        // One Back step returns directly to November 2024 (not to day 10, 9, ...).
        shell.update_in(cx, |s, window, cx| s.travel(Previous, window, cx));
        assert_eq!(
            visit(cx).map(|v| v.when),
            Some(nov_2024),
            "Back after scrolling across 10 days must return straight to the Month visit"
        );

        // Forward returns straight to day 11 where scrolling ended.
        shell.update_in(cx, |s, window, cx| s.travel(Next, window, cx));
        assert_eq!(visit(cx).map(|v| v.when), Some(day11));
    }
}

#[cfg(test)]
pub(crate) mod reopen_tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use gpui::{Entity, WindowHandle, px, size};
    use ritornel_contract::{
        AlbumGetParams, AlbumRef, ArtistGetParams, ArtistId, ErrorCode, Event, Frame, Id,
        LibraryChange, LibraryEvent, LibraryId, ListParams, Predicate, RecordingId, ReleaseGroupId,
        ReleaseId, Request, Response, RpcError, ServerRole, TrackId,
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::link::{LinkEvent, State as LinkState};
    use crate::net::Net;
    use crate::places::tests::{Asked, until};

    fn album_row(id: Id, artist_id: Id, title: &str) -> Arc<TileRow> {
        let album_ref = AlbumRef::ReleaseGroup { id: id.into() };
        Arc::new(TileRow {
            subject: Subject::Album(album_ref),
            shown_release_id: None,
            id,
            title: title.to_owned().into(),
            artist: "Invented Artist".into(),
            names: (Some("Invented Artist".into()), Some(title.to_owned())),
            initial: Default::default(),
            round: false,
            art: None,
            soft: theme::soft(title),
            no_cover: Some(title.to_owned()),
            artist_id: Some(artist_id),
            year: Some(2024),
            plays: None,
        })
    }

    fn album_page_json(id: Id, artist_id: Id, title: &str, rev: u64, tracks: usize) -> Value {
        let group = ReleaseGroupId::from(id);
        let release = ReleaseId::from(id);
        let track_rows: Vec<Value> = (0..tracks)
            .map(|idx| {
                let mut bytes = [0x40u8; 16];
                bytes[15] = idx as u8;
                json!({
                    "trackId": TrackId::from(Id::from_bytes(bytes)),
                    "recordingId": RecordingId::from(Id::from_bytes(bytes)),
                    "title": format!("Invented Track {}", idx + 1),
                    "track": (idx + 1) as i64,
                    "disc": 1i64,
                    "durationMs": 210_000i64,
                    "copies": [],
                    "loved": false,
                    "playCount": 0u64,
                })
            })
            .collect();
        json!({
            "ref": AlbumRef::ReleaseGroup { id: group },
            "title": title,
            "artistCredit": { "text": "Invented Artist", "artistIds": [ArtistId::from(artist_id)] },
            "releaseId": release,
            "releaseGroupId": group,
            "trackCount": tracks as u64,
            "durationMs": tracks as u64 * 210_000,
            "versionCount": 1u64,
            "shelf": "albums",
            "tracks": track_rows,
            "versions": [],
            "libraryRevision": rev,
            "catalogRevision": rev,
        })
    }

    fn artist_page_json(artist_id: Id, name: &str, rev: u64) -> Value {
        json!({
            "artistId": ArtistId::from(artist_id),
            "name": name,
            "albumCount": 18u64,
            "trackCount": 180u64,
            "portrait": false,
            "libraryRevision": rev,
            "catalogRevision": rev,
        })
    }

    fn albums_list_json(artist_id: Id, count: usize, rev: u64) -> Value {
        let items: Vec<Value> = (0..count)
            .map(|idx| {
                let mut bytes = [0x60u8; 16];
                bytes[15] = idx as u8;
                let id = Id::from_bytes(bytes);
                let group = ReleaseGroupId::from(id);
                json!({
                    "ref": AlbumRef::ReleaseGroup { id: group },
                    "title": format!("Invented Record {}", idx + 1),
                    "artistCredit": {
                        "text": "Invented Artist",
                        "artistIds": [ArtistId::from(artist_id)],
                    },
                    "trackCount": 10u64,
                    "durationMs": 2_000_000u64,
                    "versionCount": 1u64,
                    "shelf": "albums",
                })
            })
            .collect();
        json!({
            "items": items,
            "total": count as u64,
            "offset": 0u64,
            "limit": 500u64,
            "catalogRevision": rev,
            "libraryRevision": rev,
            "sections": [{ "label": "Albums", "index": 0u64, "shelf": "albums" }],
        })
    }

    fn empty_tracks_list_json(rev: u64) -> Value {
        json!({
            "items": [],
            "total": 0u64,
            "offset": 0u64,
            "limit": 500u64,
            "catalogRevision": rev,
            "libraryRevision": rev,
        })
    }

    pub(crate) struct LibraryState {
        pub(crate) revision: u64,
        pub(crate) artists: HashMap<Id, String>,
        pub(crate) albums: HashMap<Id, (Id, String)>,
        /// When set, wall-level `albums.list` (no artist predicate) returns this many albums.
        pub(crate) wall_albums: Option<(Id, usize)>,
        /// Index returned by `albums.locate`.
        pub(crate) locate_index: Option<u64>,
        /// Whether `focus` fails.
        refuses_focus: bool,
    }

    impl Default for LibraryState {
        fn default() -> Self {
            Self {
                revision: 1,
                artists: HashMap::new(),
                albums: HashMap::new(),
                wall_albums: None,
                locate_index: None,
                refuses_focus: false,
            }
        }
    }

    /// Stateful in-memory fake library server for reopen tests, routing `Wall`,
    /// `Artist`, and `Album` RPCs by parameters against live library state.
    #[derive(Clone)]
    pub(crate) struct FakeLibrary {
        state: Arc<Mutex<LibraryState>>,
        pub(crate) asked: Asked,
    }

    impl FakeLibrary {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(LibraryState::default())),
                asked: Asked::default(),
            }
        }

        pub(crate) fn edit(&self, f: impl FnOnce(&mut LibraryState)) {
            f(&mut self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner));
        }

        fn respond(&self, request: Request) -> Response {
            let params = request.params.unwrap_or(Value::Null);
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let outcome = match request.method.as_str() {
                "artists.get" => match serde_json::from_value::<ArtistGetParams>(params) {
                    Ok(req) => {
                        let id = Id::from(req.artist_id);
                        match state.artists.get(&id) {
                            Some(name) => Ok(artist_page_json(id, name, state.revision)),
                            None => Err(RpcError::new(ErrorCode::NotFound, "artist not found")),
                        }
                    }
                    Err(e) => Err(RpcError::new(ErrorCode::Invalid, e.to_string())),
                },
                "albums.get" => match serde_json::from_value::<AlbumGetParams>(params) {
                    Ok(req) => {
                        let id = match req.album {
                            AlbumRef::ReleaseGroup { id } => Id::from(id),
                            AlbumRef::Release { id } => Id::from(id),
                        };
                        match state.albums.get(&id) {
                            Some((artist_id, title)) => {
                                Ok(album_page_json(id, *artist_id, title, state.revision, 28))
                            }
                            None => Err(RpcError::new(ErrorCode::NotFound, "album not found")),
                        }
                    }
                    Err(e) => Err(RpcError::new(ErrorCode::Invalid, e.to_string())),
                },
                "albums.list" => match serde_json::from_value::<ListParams>(params) {
                    Ok(req) => {
                        let by_artist =
                            req.filter
                                .as_ref()
                                .and_then(|filter| match &filter.predicate {
                                    Predicate::WithArtist { artist_id }
                                    | Predicate::ByArtist { artist_id } => {
                                        Some(Id::from(*artist_id))
                                    }
                                    _ => None,
                                });
                        if let Some(artist_id) = by_artist {
                            let count = if state.artists.contains_key(&artist_id) {
                                18
                            } else {
                                0
                            };
                            Ok(albums_list_json(artist_id, count, state.revision))
                        } else if let Some((artist_id, count)) = state.wall_albums {
                            Ok(albums_list_json(artist_id, count, state.revision))
                        } else {
                            Err(RpcError::new(ErrorCode::Unsupported, "wall list unused"))
                        }
                    }
                    Err(e) => Err(RpcError::new(ErrorCode::Invalid, e.to_string())),
                },
                "albums.locate" => {
                    let total = state.wall_albums.map_or(0, |(_, count)| count as u64);
                    Ok(json!({
                        "index": state.locate_index,
                        "total": total,
                        "catalogRevision": state.revision,
                        "libraryRevision": state.revision,
                    }))
                }
                "tracks.list" => Ok(empty_tracks_list_json(state.revision)),
                "server.hello" => Ok(json!(crate::history::tests::descriptor_with_contract(
                    ServerRole::Hub,
                    ritornel_contract::CONTRACT_VERSION,
                    None,
                ))),
                "focus" if state.refuses_focus => {
                    Err(RpcError::new(ErrorCode::Unavailable, "the hub is away"))
                }
                "focus" => Ok(json!({})),
                "events.unsubscribe" => Ok(json!({
                    "playerId": params.get("playerId"),
                    "topics": params.get("topics"),
                })),
                _ => Err(RpcError::new(ErrorCode::Unsupported, "not in this test")),
            };
            Response {
                id: Some(request.id),
                outcome,
            }
        }

        fn client(&self) -> Arc<ritornel_client::Client> {
            let (send, mut calls) = tokio::sync::mpsc::channel::<String>(64);
            let (answer, receive) = tokio::sync::mpsc::channel(64);
            let _runtime = crate::net::rt().enter();
            let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
            let fake = self.clone();
            crate::net::rt().spawn(async move {
                while let Some(text) = calls.recv().await {
                    let Ok(Frame::Request(request)) = Frame::decode(&text) else {
                        continue;
                    };
                    let params = request.params.clone().unwrap_or(Value::Null);
                    fake.asked
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((request.method.clone(), params));
                    let frame = Frame::Response(fake.respond(request));
                    if answer.send(frame.encode()).await.is_err() {
                        return;
                    }
                }
            });
            client
        }

        fn hub_net(&self, library_id: LibraryId) -> Net {
            Net::test_session(self.client(), ServerRole::Hub)
                .with_players()
                .with_library_id(library_id)
                .with_devices()
        }
    }

    /// Waits for replies already sent by `FakeLibrary` to pass through the
    /// client's FIFO reader loop and settle on GPUI's foreground executor.
    pub(crate) fn flush_client(client: &ritornel_client::Client, cx: &mut gpui::TestAppContext) {
        crate::net::rt().block_on(async {
            let _ = client.unsubscribe(&[]).await;
        });
        for _ in 0..8 {
            let _ = crate::net::rt().block_on(crate::net::rt().spawn(async {
                tokio::task::yield_now().await;
            }));
            cx.run_until_parked();
        }
    }

    fn connect_link(link: &Entity<Link>, net: Net, cx: &mut gpui::TestAppContext) -> Arc<Net> {
        let net = Arc::new(net);
        link.update(cx, |link, cx| {
            link.state = LinkState::Connected(Arc::clone(&net));
            cx.emit(LinkEvent::Connected(Arc::clone(&net)));
        });
        cx.run_until_parked();
        net
    }

    pub(crate) fn draw_window(handle: WindowHandle<MainWindow>, cx: &mut gpui::TestAppContext) {
        let _ = cx.update_window(handle.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
    }

    fn open_window(
        state: &AppState,
        cx: &mut gpui::TestAppContext,
    ) -> (WindowHandle<MainWindow>, Entity<Shell>) {
        let state = state.clone();
        let handle = cx.add_window(|window, cx| {
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        let shell = handle
            .read_with(cx, |root, _| root.shell.clone())
            .unwrap_or_else(|e| unreachable!("read main window shell: {e}"));
        cx.simulate_window_resize(handle.into(), size(px(1200.), px(720.)));
        draw_window(handle, cx);
        (handle, shell)
    }

    pub(crate) fn close_window(handle: WindowHandle<MainWindow>, cx: &mut gpui::TestAppContext) {
        let _ = cx.update_window(handle.into(), |_, window, _| window.remove_window());
        cx.run_until_parked();
    }

    pub(crate) fn setup_hub(
        library_id: LibraryId,
        cx: &mut gpui::TestAppContext,
    ) -> (AppState, FakeLibrary) {
        cx.executor().allow_parking();
        let fake = FakeLibrary::new();
        let net = fake.hub_net(library_id);
        let link = cx.update(crate::link::unlinked);
        let state = cx.update(|cx| AppState::new(link.clone(), cx));
        connect_link(&link, net, cx);
        (state, fake)
    }

    #[gpui::test]
    fn page_on_screen_is_what_the_hub_is_told(cx: &mut gpui::TestAppContext) {
        let (state, fake) = setup_hub(LibraryId::from(Id::from_bytes([1; 16])), cx);
        let net = state.link.read_with(cx, |link, _| link.net());
        let net = net.unwrap_or_else(|| unreachable!("a hub is connected"));
        let hello = crate::net::rt().block_on(net.client.hello(&ritornel_contract::HelloParams {
            presence: None,
            name: "Test".to_owned(),
            kind: ritornel_contract::ClientKind::Desktop,
            version: "0.1.0".to_owned(),
            contract_version: ritornel_contract::CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        }));
        assert!(hello.is_ok());
        let (artist, album) = (Id::from_bytes([2; 16]), Id::from_bytes([3; 16]));
        fake.edit(|s| {
            s.artists.insert(artist, "Invented Artist".into());
            s.albums.insert(album, (artist, "Invented Album".into()));
        });
        let told = |fake: &FakeLibrary| -> Vec<Value> {
            let asked = fake.asked.0.lock();
            let asked = asked.unwrap_or_else(std::sync::PoisonError::into_inner);
            let focus = asked.iter().filter(|(method, _)| method == "focus");
            focus.map(|(_, params)| params["subject"].clone()).collect()
        };
        let album = json!({"type": "album", "id": ritornel_contract::ReleaseGroupId::from(album)});
        let artist_said =
            json!({"type": "artist", "id": ritornel_contract::ArtistId::from(artist)});

        let (win, shell) = open_window(&state, cx);
        let row = album_row(Id::from_bytes([3; 16]), artist, "Invented Album");
        let _ = cx.update_window(win.into(), |_, window, cx| {
            shell.update(cx, |s, cx| s.open_album(row, None, None, window, cx));
        });
        until(cx, "the album in view", |_| told(&fake) == [album.clone()]);
        // Pages passed faster than the hub answers may go unsaid, but not the last.
        let _ = cx.update_window(win.into(), |_, window, cx| {
            shell.update(cx, |s, cx| {
                s.back(window, cx);
                s.open_artist(artist, "Invented Artist".into(), window, cx);
            });
        });
        until(cx, "the artist in view", |_| {
            told(&fake).last() == Some(&artist_said)
        });
        // One that failed counts as unsaid, and is said again with the next.
        fake.edit(|s| s.refuses_focus = true);
        let count = told(&fake).len();
        let (link, subject) = (
            state.link.clone(),
            ritornel_contract::LibrarySubject::Release {
                id: Id::from_bytes([4; 16]).into(),
            },
        );
        for asked in 1..=2 {
            link.update(cx, |link, cx| link.focus(Some(subject), cx));
            until(cx, "told again", |_| told(&fake).len() == count + asked);
            flush_client(&net.client, cx);
        }
        fake.edit(|s| s.refuses_focus = false);
        close_window(win, cx);
        until(cx, "nothing in view", |_| {
            told(&fake).last() == Some(&Value::Null)
        });
    }

    #[gpui::test]
    fn reopening_restores_deep_page_scroll_and_history_while_resetting_panels(
        cx: &mut gpui::TestAppContext,
    ) {
        let lib = LibraryId::from(Id::from_bytes([1; 16]));
        let (state, fake) = setup_hub(lib, cx);
        let artist_id = Id::from_bytes([2; 16]);
        let album_id = Id::from_bytes([3; 16]);
        fake.edit(|s| {
            s.artists.insert(artist_id, "Invented Artist".into());
            s.albums
                .insert(album_id, (artist_id, "Invented Album".into()));
        });

        let (win1, shell1) = open_window(&state, cx);
        let wall1 = shell1.read_with(cx, |s, _| s.wall.clone());

        // Set up per-collection Library visits (Albums filtered + scrolled, Artists scrolled).
        wall1.update(cx, |_, cx| cx.emit(Choice::Collection(WallKind::Albums)));
        wall1.update(cx, |_, cx| {
            cx.emit(Choice::Filter(Some(crate::wall::Rule::Type(
                ritornel_contract::RecordType::Single,
            ))));
        });
        wall1.update(cx, |w, _| w.top = 320.);
        wall1.update(cx, |_, cx| cx.emit(Choice::Collection(WallKind::Artists)));
        wall1.update(cx, |w, _| w.top = 180.);

        // Navigate Library -> Artist -> Album and scroll both pages.
        let _ = cx.update_window(win1.into(), |_, window, cx| {
            shell1.update(cx, |s, cx| {
                s.open_artist(artist_id, "Invented Artist".into(), window, cx);
            });
        });
        let artist = shell1.read_with(cx, |s, _| match s.pages.current() {
            Page::Artist { artist, .. } => Some(artist.clone()),
            _ => None,
        });
        let artist = artist.unwrap_or_else(|| unreachable!("artist page open"));
        until(cx, "artist loaded", |cx| {
            artist.read_with(cx, |a, _| a.ready())
        });
        draw_window(win1, cx);
        let artist_scroll = artist.read_with(cx, |a, _| a.scroll.clone());
        artist_scroll.update(cx, |s, cx| s.jump(140., 600., cx));
        let artist_top = artist_scroll.read_with(cx, |s, _| s.top());
        assert!(artist_top > 0., "artist page scrolled before opening album");

        let row = album_row(album_id, artist_id, "Invented Album");
        let _ = cx.update_window(win1.into(), |_, window, cx| {
            shell1.update(cx, |s, cx| s.open_album(row, None, None, window, cx));
        });
        let album = shell1
            .read_with(cx, |s, _| s.album_page())
            .unwrap_or_else(|| unreachable!("album page open"));
        until(cx, "album loaded", |cx| {
            album.read_with(cx, |a, _| a.ready())
        });
        draw_window(win1, cx);
        let album_scroll = album.read_with(cx, |a, _| a.scroll.clone());
        album_scroll.update(cx, |s, cx| s.jump(260., 600., cx));
        let album_top = album_scroll.read_with(cx, |s, _| s.top());
        assert!(album_top > 0., "album page scrolled before closing window");

        // Open window-local Up Next panel so we verify it resets on close.
        shell1.update(cx, |s, cx| s.toggle_card(Some(true), cx));
        assert!(state.player.read_with(cx, |p, _| p.open));

        // Close window 1: navigation is parked, window-local panels reset.
        close_window(win1, cx);
        assert!(state.nav.read_with(cx, |nav, _| nav.has_saved()));
        assert!(!state.player.read_with(cx, |p, _| p.open));

        // Reopen window 2: restores Album 1 + scroll + Back/Forward + Library visits.
        let (win2, shell2) = open_window(&state, cx);
        assert!(!state.nav.read_with(cx, |nav, _| nav.has_saved()));
        let reopened_album = shell2
            .read_with(cx, |s, _| s.album_page())
            .unwrap_or_else(|| unreachable!("reopened on album page"));
        assert_eq!(reopened_album, album);
        assert!(
            (reopened_album.read_with(cx, |a, cx| a.scroll.read(cx).top()) - album_top).abs() < 1.,
            "album scroll position preserved across reopen"
        );
        assert!(shell2.read_with(cx, |s, _| s.pages.can_move(Previous)));
        assert!(!state.player.read_with(cx, |p, _| p.open));
        assert!(shell2.read_with(cx, |s, _| s.lean.is_none()));

        // Back returns to Artist with its scroll position intact.
        let _ = cx.update_window(win2.into(), |_, window, cx| {
            shell2.update(cx, |s, cx| s.back(window, cx));
        });
        draw_window(win2, cx);
        assert_eq!(
            shell2.read_with(cx, |s, cx| s.artist_here(cx)),
            Some(artist_id)
        );
        assert!(
            (artist.read_with(cx, |a, cx| a.scroll.read(cx).top()) - artist_top).abs() < 1.,
            "artist scroll position preserved across reopen"
        );

        // Back again returns to Library (Artists at top=180), and switching to
        // Albums restores the saved Albums collection visit (Single filter + top=320).
        let _ = cx.update_window(win2.into(), |_, window, cx| {
            shell2.update(cx, |s, cx| s.back(window, cx));
        });
        cx.run_until_parked();
        let wall2 = shell2.read_with(cx, |s, _| s.wall.clone());
        assert_eq!(
            wall2.read_with(cx, |w, _| (w.kind, w.top)),
            (WallKind::Artists, 180.)
        );
        wall2.update(cx, |_, cx| cx.emit(Choice::Collection(WallKind::Albums)));
        cx.run_until_parked();
        assert_eq!(
            wall2.read_with(cx, |w, _| (w.kind, w.top)),
            (WallKind::Albums, 320.)
        );
        let release = shell2.read_with(cx, |s, _| {
            let Page::Library { visit, .. } = s.pages.current() else {
                unreachable!("on Library")
            };
            visit.rules.active().find_map(|r| match r {
                crate::wall::Rule::Type(kind) => Some(kind),
                _ => None,
            })
        });
        assert_eq!(release, Some(ritornel_contract::RecordType::Single));

        // Closing directly on a filtered, scrolled Library page and reopening
        // restores the exact collection, filter, and scroll offset into the new Wall.
        close_window(win2, cx);
        let (_win3, shell3) = open_window(&state, cx);
        let wall3 = shell3.read_with(cx, |s, _| s.wall.clone());
        assert_eq!(
            wall3.read_with(cx, |w, _| (w.kind, w.top)),
            (WallKind::Albums, 320.)
        );
        let release3 = shell3.read_with(cx, |s, _| {
            let Page::Library { visit, .. } = s.pages.current() else {
                unreachable!("reopened on Library")
            };
            visit.rules.active().find_map(|r| match r {
                crate::wall::Rule::Type(kind) => Some(kind),
                _ => None,
            })
        });
        assert_eq!(release3, Some(ritornel_contract::RecordType::Single));
    }

    #[gpui::test]
    fn reopening_after_library_change_falls_back_when_album_or_artist_removed(
        cx: &mut gpui::TestAppContext,
    ) {
        let lib = LibraryId::from(Id::from_bytes([10; 16]));
        let (state, fake) = setup_hub(lib, cx);
        let artist_id = Id::from_bytes([11; 16]);
        let album_id = Id::from_bytes([12; 16]);
        fake.edit(|s| {
            s.artists.insert(artist_id, "Invented Artist".into());
            s.albums
                .insert(album_id, (artist_id, "Vanishing Album".into()));
        });

        // Part 1: Album removed while closed, Artist still exists -> falls back to Artist.
        let (win1, shell1) = open_window(&state, cx);
        let _ = cx.update_window(win1.into(), |_, window, cx| {
            shell1.update(cx, |s, cx| {
                s.open_artist(artist_id, "Invented Artist".into(), window, cx);
            });
        });
        let artist = shell1.read_with(cx, |s, _| match s.pages.current() {
            Page::Artist { artist, .. } => Some(artist.clone()),
            _ => None,
        });
        let artist = artist.unwrap_or_else(|| unreachable!("artist open"));
        until(cx, "artist loaded", |cx| {
            artist.read_with(cx, |a, _| a.ready())
        });

        let _ = cx.update_window(win1.into(), |_, window, cx| {
            shell1.update(cx, |s, cx| {
                s.open_album(
                    album_row(album_id, artist_id, "Vanishing Album"),
                    None,
                    None,
                    window,
                    cx,
                );
            });
        });
        let album = shell1
            .read_with(cx, |s, _| s.album_page())
            .unwrap_or_else(|| unreachable!("album open"));
        until(cx, "album loaded", |cx| {
            album.read_with(cx, |a, _| a.ready())
        });

        close_window(win1, cx);
        let reads_before = fake.asked.of("albums.get").len();
        fake.edit(|s| {
            s.albums.remove(&album_id);
            s.revision = 2;
        });
        state.link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 2,
                changed: vec![LibraryChange::Membership],
            })));
        });
        cx.run_until_parked();
        assert_eq!(
            fake.asked.of("albums.get").len(),
            reads_before,
            "parked album must not poll the server while main window is closed"
        );

        let (win2, shell2) = open_window(&state, cx);
        until(cx, "removed album falls back to artist", |cx| {
            shell2.read_with(cx, |s, cx| s.artist_here(cx) == Some(artist_id))
        });
        until(cx, "fallback artist refresh asked", |_| {
            fake.asked.of("artists.get").len() >= 2
                && fake.asked.of("albums.list").len() >= 3
                && fake.asked.of("tracks.list").len() >= 2
        });
        if let Some(net) = state.link.read_with(cx, |l, _| l.net()) {
            flush_client(&net.client, cx);
        }
        assert!(
            album.read_with(cx, |a, _| a.is_gone()),
            "removed album cleared its stale state"
        );
        assert!(
            !shell2.read_with(cx, |s, _| s.pages.can_move(Next)),
            "removed album must not remain in Forward history"
        );
        assert_eq!(
            state
                .notices
                .read_with(cx, |n, _| n.shown().map(|s| s.text.as_ref().to_owned())),
            Some("That record is no longer in the library".to_owned()),
            "falling back from a removed album posts a short notice"
        );

        // Part 2: Artist is also removed while closed -> falls back cleanly to Library.
        close_window(win2, cx);
        fake.edit(|s| {
            s.artists.remove(&artist_id);
            s.revision = 3;
        });
        state.link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 3,
                catalog_revision: 3,
                changed: vec![LibraryChange::Membership],
            })));
        });
        cx.run_until_parked();

        let (_win3, shell3) = open_window(&state, cx);
        until(cx, "removed artist falls back to library", |cx| {
            shell3.read_with(cx, |s, _| matches!(s.pages.current(), Page::Library { .. }))
        });
        assert!(artist.read_with(cx, |a, _| a.is_gone()));
        assert!(!shell3.read_with(cx, |s, _| s.pages.can_move(Next)));
        assert_eq!(
            state
                .notices
                .read_with(cx, |n, _| n.shown().map(|s| s.text.as_ref().to_owned())),
            Some("That artist is no longer in the library".to_owned()),
        );
    }

    #[gpui::test]
    fn reopening_on_library_relocates_anchored_row_in_new_wall(cx: &mut gpui::TestAppContext) {
        let lib = LibraryId::from(Id::from_bytes([18; 16]));
        let (state, fake) = setup_hub(lib, cx);
        let artist_id = Id::from_bytes([19; 16]);

        // Load 40 albums into Window 1's wall, draw, and scroll down so `Visit` captures an anchor.
        fake.edit(|s| s.wall_albums = Some((artist_id, 40)));
        let (win1, shell1) = open_window(&state, cx);
        let wall1 = shell1.read_with(cx, |s, _| s.wall.clone());
        wall1.update(cx, |w, cx| w.collection(WallKind::Albums, cx));
        until(cx, "wall1 loaded 40 albums", |cx| {
            wall1.update(cx, |w, _| w.ready() && w.row(39).is_some())
        });
        draw_window(win1, cx);
        wall1.update(cx, |w, cx| {
            w.top = 560.;
            cx.notify();
        });
        draw_window(win1, cx);
        let old_top = wall1.read_with(cx, |w, _| w.top);
        assert!(old_top >= 500.);

        // Close Window 1 -> navigation parks the Library visit with its subject anchor.
        close_window(win1, cx);

        // Library changed while closed: the anchored album shifted down to index 28.
        fake.edit(|s| {
            s.revision = 2;
            s.locate_index = Some(28);
        });

        let (win2, shell2) = open_window(&state, cx);
        let wall2 = shell2.read_with(cx, |s, _| s.wall.clone());
        until(cx, "wall2 loaded and located anchor", |cx| {
            !fake.asked.of("albums.locate").is_empty()
                && wall2.update(cx, |w, _| w.ready() && w.row(39).is_some())
        });
        draw_window(win2, cx);
        until(cx, "wall2 settled relocated offset", |cx| {
            draw_window(win2, cx);
            wall2.read_with(cx, |w, _| w.top > old_top + 100.)
        });
        assert!(wall2.read_with(cx, |w, _| w.kind == WallKind::Albums));
        close_window(win2, cx);
    }

    #[gpui::test]
    fn reopening_after_same_library_reconnect_restores_page(cx: &mut gpui::TestAppContext) {
        let lib1 = LibraryId::from(Id::from_bytes([21; 16]));
        let artist_id = Id::from_bytes([23; 16]);
        let album_id = Id::from_bytes([24; 16]);

        let (state, fake1) = setup_hub(lib1, cx);
        fake1.edit(|s| {
            s.artists.insert(artist_id, "Invented Artist".into());
            s.albums
                .insert(album_id, (artist_id, "Reconnected Album".into()));
        });
        let (win1, shell1) = open_window(&state, cx);

        let _ = cx.update_window(win1.into(), |_, window, cx| {
            shell1.update(cx, |s, cx| {
                s.open_album(
                    album_row(album_id, artist_id, "Reconnected Album"),
                    None,
                    None,
                    window,
                    cx,
                );
            });
        });
        let album = shell1
            .read_with(cx, |s, _| s.album_page())
            .unwrap_or_else(|| unreachable!("album open"));
        until(cx, "album loaded", |cx| {
            album.read_with(cx, |a, _| a.ready())
        });
        draw_window(win1, cx);
        album
            .read_with(cx, |a, _| a.scroll.clone())
            .update(cx, |s, cx| s.jump(190., 600., cx));
        let kept_top = album.read_with(cx, |a, cx| a.scroll.read(cx).top());
        assert!(kept_top > 0.);

        // Close window 1, drop connection, reconnect to the SAME library -> preserved.
        close_window(win1, cx);
        state.link.update(cx, |link, cx| {
            link.state = LinkState::Looking;
            cx.emit(LinkEvent::Away);
        });
        let fake2 = FakeLibrary::new();
        fake2.edit(|s| {
            s.revision = 2;
            s.artists.insert(artist_id, "Invented Artist".into());
            s.albums
                .insert(album_id, (artist_id, "Reconnected Album".into()));
        });
        let net2 = connect_link(&state.link, fake2.hub_net(lib1), cx);
        assert!(state.nav.read_with(cx, |nav, _| nav.has_saved()));
        assert!(fake2.asked.of("albums.get").is_empty());

        let (win2, shell2) = open_window(&state, cx);
        assert_eq!(
            shell2.read_with(cx, |s, _| s.album_page()),
            Some(album.clone())
        );
        until(cx, "reopened album refreshed on new session", |_| {
            fake2.asked.of("albums.get").len() == 1 && fake2.asked.of("albums.list").len() == 1
        });
        flush_client(&net2.client, cx);
        assert!((album.read_with(cx, |a, cx| a.scroll.read(cx).top()) - kept_top).abs() < 1.);
        close_window(win2, cx);
    }

    #[gpui::test]
    fn reopening_after_satellite_hub_switch_resets_to_library(cx: &mut gpui::TestAppContext) {
        let lib1 = LibraryId::from(Id::from_bytes([25; 16]));
        let lib2 = LibraryId::from(Id::from_bytes([26; 16]));
        let artist_id = Id::from_bytes([27; 16]);
        let album_id = Id::from_bytes([28; 16]);

        cx.executor().allow_parking();
        let fake = FakeLibrary::new();
        fake.edit(|s| {
            s.artists.insert(artist_id, "Invented Artist".into());
            s.albums
                .insert(album_id, (artist_id, "Satellite Album".into()));
        });
        let sat_client = fake.client();
        let link = cx.update(crate::link::unlinked);
        let sat_hub1 =
            Arc::new(Net::satellite(Arc::clone(&sat_client), true).with_library_id(lib1));
        link.update(cx, |link, cx| {
            link.state = LinkState::Connected(Arc::clone(&sat_hub1));
            cx.emit(LinkEvent::Connected(Arc::clone(&sat_hub1)));
        });
        let state = cx.update(|cx| {
            cx.set_global(crate::remember::Looks::remembered());
            AppState::new(link.clone(), cx)
        });

        let (win1, shell1) = open_window(&state, cx);
        let _ = cx.update_window(win1.into(), |_, window, cx| {
            shell1.update(cx, |s, cx| {
                s.open_album(
                    album_row(album_id, artist_id, "Satellite Album"),
                    None,
                    None,
                    window,
                    cx,
                );
            });
        });
        let sat_album = shell1
            .read_with(cx, |s, _| s.album_page())
            .unwrap_or_else(|| unreachable!("satellite album open"));
        until(cx, "satellite album loaded", |cx| {
            sat_album.read_with(cx, |a, _| a.ready())
        });
        close_window(win1, cx);

        // Same hub goes away and returns -> navigation stays parked.
        let sat_away =
            Arc::new(Net::satellite(Arc::clone(&sat_client), false).with_library_id(lib1));
        let sat_back =
            Arc::new(Net::satellite(Arc::clone(&sat_client), true).with_library_id(lib1));
        state.link.update(cx, |link, cx| {
            link.state = LinkState::Connected(Arc::clone(&sat_away));
            cx.emit(LinkEvent::Restated(Arc::clone(&sat_away)));
            link.state = LinkState::Connected(Arc::clone(&sat_back));
            cx.emit(LinkEvent::Restated(Arc::clone(&sat_back)));
        });
        cx.run_until_parked();
        assert!(state.nav.read_with(cx, |nav, _| nav.has_saved()));

        // Switch to Hub 2's library -> parked navigation is discarded and reopen lands on Library.
        let sat_hub2 =
            Arc::new(Net::satellite(Arc::clone(&sat_client), true).with_library_id(lib2));
        state.link.update(cx, |link, cx| {
            link.state = LinkState::Connected(Arc::clone(&sat_hub2));
            cx.emit(LinkEvent::Restated(Arc::clone(&sat_hub2)));
        });
        cx.run_until_parked();
        assert!(!state.nav.read_with(cx, |nav, _| nav.has_saved()));

        let (win2, shell2) = open_window(&state, cx);
        assert!(shell2.read_with(cx, |s, _| matches!(s.pages.current(), Page::Library { .. })));
        assert!(!shell2.read_with(cx, |s, _| s.pages.can_move(Previous)));
        close_window(win2, cx);
    }

    #[gpui::test]
    fn unlinking_while_open_resets_album_to_library_without_polling(cx: &mut gpui::TestAppContext) {
        let lib = LibraryId::from(Id::from_bytes([29; 16]));
        let artist_id = Id::from_bytes([30; 16]);
        let album_id = Id::from_bytes([31; 16]);

        let (state, fake) = setup_hub(lib, cx);
        fake.edit(|s| {
            s.artists.insert(artist_id, "Invented Artist".into());
            s.albums
                .insert(album_id, (artist_id, "Before Unlink".into()));
        });
        let (win1, shell1) = open_window(&state, cx);
        let _ = cx.update_window(win1.into(), |_, window, cx| {
            shell1.update(cx, |s, cx| {
                s.open_album(
                    album_row(album_id, artist_id, "Before Unlink"),
                    None,
                    None,
                    window,
                    cx,
                );
            });
        });
        let album = shell1
            .read_with(cx, |s, _| s.album_page())
            .unwrap_or_else(|| unreachable!("album open"));
        until(cx, "album loaded", |cx| {
            album.read_with(cx, |a, _| a.ready())
        });

        // Unlink to Unassigned while on the Album page: resets to Library and sends no list RPC.
        let unassigned_fake = FakeLibrary::new();
        let unassigned = Arc::new(Net::test_session(
            unassigned_fake.client(),
            ServerRole::Unassigned,
        ));
        state.link.update(cx, |link, cx| {
            link.state = LinkState::Connected(Arc::clone(&unassigned));
            cx.emit(LinkEvent::Restated(Arc::clone(&unassigned)));
        });
        cx.run_until_parked();
        assert!(shell1.read_with(cx, |s, _| matches!(s.pages.current(), Page::Library { .. })));
        assert!(!shell1.read_with(cx, |s, _| s.pages.can_move(Previous)));
        assert!(unassigned_fake.asked.of("artists.list").is_empty());
        assert!(unassigned_fake.asked.of("albums.list").is_empty());
        close_window(win1, cx);
    }

    #[gpui::test]
    fn closing_and_reopening_twice_keeps_history_events_and_devices_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        let lib = LibraryId::from(Id::from_bytes([40; 16]));
        let (state, fake) = setup_hub(lib, cx);
        let artist_id = Id::from_bytes([41; 16]);
        let album1_id = Id::from_bytes([42; 16]);
        let album2_id = Id::from_bytes([43; 16]);
        fake.edit(|s| {
            s.artists.insert(artist_id, "Twice Artist".into());
            s.albums
                .insert(album1_id, (artist_id, "First Album".into()));
            s.albums
                .insert(album2_id, (artist_id, "Second Album".into()));
        });

        // Window 1: Library -> Devices -> Artist -> Album 1.
        let (win1, shell1) = open_window(&state, cx);
        shell1.update(cx, |s, cx| s.go(Tab::Devices, cx));
        let _ = cx.update_window(win1.into(), |_, window, cx| {
            shell1.update(cx, |s, cx| {
                s.open_artist(artist_id, "Twice Artist".into(), window, cx);
            });
        });
        let _ = cx.update_window(win1.into(), |_, window, cx| {
            shell1.update(cx, |s, cx| {
                s.open_album(
                    album_row(album1_id, artist_id, "First Album"),
                    None,
                    None,
                    window,
                    cx,
                );
            });
        });
        let album1 = shell1
            .read_with(cx, |s, _| s.album_page())
            .unwrap_or_else(|| unreachable!("album1 open"));
        until(cx, "album1 loaded", |cx| {
            album1.read_with(cx, |a, _| a.ready())
        });

        // Close #1 -> Reopen #1.
        close_window(win1, cx);
        let (win2, shell2) = open_window(&state, cx);
        assert_eq!(
            shell2.read_with(cx, |s, _| s.album_page()),
            Some(album1.clone())
        );

        // Album1's event subscription must be rebound to Window 2's Shell:
        // opening Album 2 from Album 1 must navigate in Window 2.
        album1.update(cx, |_, cx| {
            cx.emit(AlbumEvent::Open(
                album_row(album2_id, artist_id, "Second Album"),
                None,
            ));
        });
        cx.run_until_parked();
        let album2 = shell2
            .read_with(cx, |s, _| s.album_page())
            .unwrap_or_else(|| unreachable!("album2 opened via rebound subscription"));
        assert_eq!(album2.read_with(cx, |a, _| a.row.id), album2_id);
        until(cx, "album2 loaded", |cx| {
            album2.read_with(cx, |a, _| a.ready())
        });

        // Close #2 -> Reopen #2.
        close_window(win2, cx);
        let (win3, shell3) = open_window(&state, cx);
        assert_eq!(
            shell3.read_with(cx, |s, _| s.album_page()),
            Some(album2.clone())
        );

        // Album2's subscription is rebound to Window 3: up_to_artist navigates to Artist.
        album2.update(cx, |_, cx| {
            cx.emit(AlbumEvent::Artist(artist_id, "Twice Artist".into()));
        });
        cx.run_until_parked();
        assert_eq!(
            shell3.read_with(cx, |s, cx| s.artist_here(cx)),
            Some(artist_id)
        );

        // Step back through Album 2 -> Album 1 -> Artist -> Devices and verify
        // DevicesPage's focus handle was rebound to Window 3's Shell.
        for _ in 0..4 {
            let _ = cx.update_window(win3.into(), |_, window, cx| {
                shell3.update(cx, |s, cx| s.back(window, cx));
            });
            cx.run_until_parked();
        }
        let devices = shell3.read_with(cx, |s, _| match s.pages.current() {
            Page::Devices(devices) => Some(devices.clone()),
            _ => None,
        });
        let devices = devices.unwrap_or_else(|| unreachable!("back reached Devices"));
        let _ = cx.update_window(win3.into(), |_, window, cx| {
            devices.update(cx, |d, cx| d.focus_field(window, cx));
        });
        assert!(
            cx.update_window(win3.into(), |_, window, cx| devices
                .read(cx)
                .holds_keys(window, cx))
                .unwrap_or(false)
        );
        // Leaving Devices returns focus to Window 3's shell focus handle.
        shell3.update(cx, |s, cx| s.go(Tab::History, cx));
        let _ = cx.update_window(win3.into(), |_, window, _| window.refresh());
        cx.run_until_parked();
        assert!(
            cx.update_window(win3.into(), |_, window, cx| shell3
                .read(cx)
                .focus
                .is_focused(window))
                .unwrap_or(false)
        );
    }

    fn mount_hub_window<'a>(
        state: &AppState,
        cx: &'a mut gpui::TestAppContext,
    ) -> (Entity<Shell>, &'a mut gpui::VisualTestContext) {
        let state = state.clone();
        let (root, cx) = cx.add_window_view(|window, cx| {
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        let shell = root.read_with(cx, |root, _| root.shell.clone());
        cx.simulate_resize(size(px(1200.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        (shell, cx)
    }

    /// Partly gone up under the title bar, it stays under it on its way out.
    #[gpui::test]
    fn cover_that_leaves_with_its_page_stays_off_the_title_bar(cx: &mut gpui::TestAppContext) {
        use std::time::Duration;

        let (state, fake) = setup_hub(LibraryId::from(Id::from_bytes([62; 16])), cx);
        let (artist, album) = (Id::from_bytes([63; 16]), Id::from_bytes([64; 16]));
        fake.edit(|s| {
            s.artists.insert(artist, "Invented Artist".into());
            s.albums.insert(album, (artist, "Invented Album".into()));
            s.wall_albums = Some((artist, 40));
        });
        let (shell, cx) = mount_hub_window(&state, cx);
        cx.simulate_resize(size(px(1200.), px(560.)));
        let row = album_row(album, artist, "Invented Album");
        cx.update(|window, cx| {
            shell.update(cx, |s, cx| s.open_album(row, None, None, window, cx));
        });
        let page = shell.read_with(cx, |s, _| s.album_page());
        let page = page.unwrap_or_else(|| unreachable!("opened the album"));
        let deadline = Instant::now() + Duration::from_secs(60);
        while cx.debug_bounds("album-more").is_none() {
            assert!(Instant::now() < deadline, "it never read the album");
            cx.run_until_parked();
            std::thread::yield_now();
        }
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            });
        };
        shell.update(cx, |s, _| {
            s.arrival = crate::moves::Arrival::settled();
            s.leaving = None;
        });
        draw(cx);
        let scroll = page.read_with(cx, |page, _| page.scroll.clone());
        scroll.update(cx, |scroll, cx| scroll.jump(1180., 432., cx));
        draw(cx);
        let cover = |cx: &mut gpui::VisualTestContext, name| {
            let at = cx.debug_bounds(name);
            let at = at.unwrap_or_else(|| unreachable!("{name} is not drawn"));
            cx.update(|window, _| {
                let at = at.scale(window.scale_factor());
                let quads = window.rendered_scene().quads.iter();
                let masks = quads
                    .filter(|quad| quad.bounds == at)
                    .map(|quad| quad.content_mask.bounds.top().0 / window.scale_factor());
                (at.top().0 / window.scale_factor(), masks.reduce(f32::min))
            })
        };
        let (top, clip) = cover(cx, "album-cover");
        assert!(top < TITLE_BAR && clip == Some(TITLE_BAR), "{top} {clip:?}");

        // From here the clock goes on only as it is told to, and motion is on
        // even on headless runners whose system disables animations.
        let _motion = crate::platform::MotionGuard::reduce_motion(false);
        let start = Instant::now();
        let clock = crate::moves::PinGuard::at(start);
        cx.update(|window, cx| shell.update(cx, |s, cx| s.back(window, cx)));
        let mut seen = 0;
        for ms in [0, 16, 48, 80] {
            clock.set(start + Duration::from_millis(ms));
            draw(cx);
            if shell.read_with(cx, |s, _| s.carry.is_none()) {
                break;
            }
            let (left, clip) = cover(cx, "flying-cover");
            assert!((left - top).abs() < 1., "{left} from {top} at {ms}");
            assert_eq!(clip, Some(TITLE_BAR), "at {ms}");
            seen += 1;
        }
        assert!(seen > 1, "the cover was not seen to leave");
    }

    fn header_quad(
        scene: &gpui::Scene,
        header_scaled: gpui::Bounds<gpui::ScaledPixels>,
    ) -> Option<(usize, &gpui::Quad)> {
        scene.quads.iter().enumerate().find(|(_, q)| {
            (q.bounds.origin.x - header_scaled.origin.x).0.abs() < 1.
                && (q.bounds.origin.y - header_scaled.origin.y).0.abs() < 1.
                && (q.bounds.size.width - header_scaled.size.width).0.abs() < 1.
                && (q.bounds.size.height - header_scaled.size.height).0.abs() < 1.
        })
    }

    fn assert_faded_scene_clip(
        label: &str,
        scale: f32,
        (header_selector, clip_selector): (&'static str, &'static str),
        rest_bg: gpui::Background,
        expected_opacity: f32,
        exact: bool,
        cx: &mut gpui::VisualTestContext,
    ) {
        assert!(
            expected_opacity > 0. && expected_opacity < 1.,
            "{label} @{scale}x: expected partial opacity in (0, 1), got {expected_opacity}"
        );
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        let header = cx
            .debug_bounds(header_selector)
            .unwrap_or_else(|| unreachable!("{label} @{scale}x: {header_selector} missing"));
        let clip_box = cx
            .debug_bounds(clip_selector)
            .unwrap_or_else(|| unreachable!("{label} @{scale}x: {clip_selector} missing"));
        let max_gap = if exact { 1e-3 } else { 1. + 1e-3 };
        let box_gap_dp = (f32::from(clip_box.top()) - f32::from(header.bottom())) * scale;
        assert!(
            box_gap_dp >= -1e-3 && box_gap_dp <= max_gap,
            "{label} @{scale}x: {clip_selector} top {:?} vs {header_selector} bottom {:?} \
             ({box_gap_dp:.2} dp)",
            clip_box.top(),
            header.bottom(),
        );

        cx.update(|window, _| {
            let scene = window.rendered_scene();
            let header_scaled = header.scale(scale);
            let header_bottom = header_scaled.bottom();
            let page_top = TITLE_BAR * scale;
            let (header_idx, hq) = header_quad(scene, header_scaled).unwrap_or_else(|| {
                unreachable!("{label} @{scale}x: {header_selector} quad missing")
            });
            assert!(
                hq.background != rest_bg,
                "{label} @{scale}x: expected {header_selector} quad painted at partial fade opacity"
            );
            if let (Some(rest), Some(faded)) = (rest_bg.as_solid(), hq.background.as_solid()) {
                let want = rest.a * expected_opacity;
                assert!(
                    (faded.a - want).abs() < 0.02,
                    "{label} @{scale}x: {header_selector} alpha {:.3} != expected {want:.3}",
                    faded.a,
                );
            }

            let viewport_h = f32::from(window.viewport_size().height) * scale;
            let mut min_straddling_mask_top: Option<f32> = None;
            for q in scene.quads.iter().take(header_idx) {
                // Skip full-window/full-width/full-height shell layers
                // (ground, edge_fade, veil, holds_ground).
                if q.bounds.size.width.0 >= header_scaled.size.width.0 - 1.
                    || q.bounds.size.height.0 >= viewport_h - 1.
                    || q.bounds.bottom().0 <= page_top + 1.
                {
                    continue;
                }
                let visible = q.bounds.intersect(&q.content_mask.bounds);
                assert!(
                    visible.is_empty() || visible.top().0 >= header_bottom.0 - 1e-3,
                    "{label} @{scale}x: scrolled quad painted inside {header_selector}: \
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
                "{label} @{scale}x: expected faded scrolled content straddling \
                 {header_selector} bottom {header_bottom:?}"
            );
            let mask_top = min_straddling_mask_top.unwrap_or_default();
            let over_dp = mask_top - header_bottom.0;
            assert!(
                over_dp >= -1e-3 && over_dp <= max_gap,
                "{label} @{scale}x: straddling quad clip mismatch ({over_dp:.2} dp): \
                 mask_top={mask_top}, header_bottom={header_bottom:?}",
            );
        });
    }

    #[gpui::test]
    fn scrolled_wall_clips_tiles_below_pinned_header_during_fades(cx: &mut gpui::TestAppContext) {
        use std::time::Duration;

        let lib = LibraryId::from(Id::from_bytes([60; 16]));
        let (state, fake) = setup_hub(lib, cx);
        let artist_id = Id::from_bytes([61; 16]);
        fake.edit(|s| {
            s.artists.insert(artist_id, "Fade Artist".into());
            s.wall_albums = Some((artist_id, 40));
        });

        let (shell, cx) = mount_hub_window(&state, cx);
        let wall = shell.read_with(cx, |s, _| s.wall.clone());
        wall.update(cx, |_, cx| cx.emit(Choice::Collection(WallKind::Albums)));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !wall.read_with(cx, |w, _| w.listed() && w.ready()) {
            assert!(Instant::now() < deadline, "wall albums never loaded");
            cx.run_until_parked();
            std::thread::yield_now();
        }
        // Settle the launch stage so its temporary header does not sit over the wall.
        shell.update(cx, |s, cx| {
            s.launch = crate::launch::Stage::new(true, true, WallKind::Albums.name());
            cx.notify();
        });

        let mut t = Instant::now() + Duration::from_secs(1);
        let clock = crate::moves::PinGuard::at(t);

        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            cx.simulate_scale_factor_change(scale);
            shell.update(cx, |s, cx| {
                s.arrival = crate::moves::Arrival::settled();
                s.leaving = None;
                cx.notify();
            });

            // Verify rest and fractional mid-collapse seams before entering fades.
            let mut rest_bg = None;
            for (name, top, exact) in [("rest", 0., true), ("mid-collapse", 12.3, false)] {
                wall.update(cx, |w, cx| {
                    w.top = top;
                    cx.notify();
                });
                cx.update(|window, cx| {
                    window.refresh();
                    window.draw(cx).clear(cx);
                });
                let header = cx
                    .debug_bounds("library-header")
                    .unwrap_or_else(|| unreachable!("{name} @{scale}x: library-header missing"));
                if rest_bg.is_none() {
                    let bg = cx.update(|window, _| {
                        header_quad(window.rendered_scene(), header.scale(scale))
                            .unwrap_or_else(|| unreachable!("{name} @{scale}x: rest quad missing"))
                            .1
                            .background
                    });
                    assert!(
                        bg.as_solid().is_some_and(|c| (c.a - 1.).abs() < 1e-3),
                        "{name} @{scale}x: expected opaque rest header bg, got {bg:?}"
                    );
                    rest_bg = Some(bg);
                }
                let clip_box = cx
                    .debug_bounds("wall-scrolled")
                    .unwrap_or_else(|| unreachable!("{name} @{scale}x: wall-scrolled missing"));
                let gap_dp = (f32::from(clip_box.top()) - f32::from(header.bottom())) * scale;
                let max_gap = if exact { 1e-3 } else { 1. + 1e-3 };
                assert!(
                    gap_dp >= -1e-3 && gap_dp <= max_gap,
                    "{name} @{scale}x: clip top {:?} vs header bottom {:?} ({gap_dp:.2} dp)",
                    clip_box.top(),
                    header.bottom(),
                );
            }
            let rest_bg = rest_bg.unwrap_or_else(|| unreachable!("rest_bg captured"));

            // Cover collapsed (filters closed), filter drawer mid-slide, and settled open.
            for mode in ["closed", "filters-mid-slide", "filters-open"] {
                if mode == "filters-mid-slide" {
                    // Opening Filters starts the 230 ms drawer slide on the pinned clock;
                    // advance it by 40 ms so the drawer stays mid-slide (< 204 pt) across draws.
                    wall.update(cx, |w, cx| w.toggle_filters(cx));
                    cx.update(|window, cx| {
                        window.refresh();
                        window.draw(cx).clear(cx);
                    });
                    t += Duration::from_millis(40);
                    clock.set(t);
                } else if mode == "filters-open" {
                    // Advance past the 230 ms open slide so the drawer settles at 204 pt.
                    t += Duration::from_millis(240);
                    clock.set(t);
                }
                wall.update(cx, |w, cx| {
                    w.top = 90.;
                    cx.notify();
                });
                cx.update(|window, cx| {
                    window.refresh();
                    window.draw(cx).clear(cx);
                });
                let body_h = wall.read_with(cx, |w, _| w.filter_panel_width());
                let reduced = crate::platform::reduce_motion();
                if mode == "closed" {
                    assert!(
                        body_h == 0.,
                        "@{scale}x: expected closed drawer, got {body_h}"
                    );
                } else if mode == "filters-mid-slide" && !reduced {
                    assert!(
                        body_h > 0. && body_h < 204.,
                        "@{scale}x: expected mid-slide drawer height in (0, 204), got {body_h}"
                    );
                } else {
                    assert!(
                        (body_h - 204.).abs() < 1e-3,
                        "@{scale}x: expected settled open drawer height 204, got {body_h}"
                    );
                }
                let exact = mode != "filters-mid-slide" || reduced;

                // Leaving Library (fading out to History) at a pinned 30 ms into LEAVE_MS.
                let (leaving_opacity, incoming_opacity) = shell.update(cx, |s, cx| {
                    s.go(Tab::History, cx);
                    let started = t - Duration::from_millis(30);
                    s.arrival.still = false;
                    s.arrival.started = started;
                    s.arrival.ready = Some(started);
                    s.leaving = Some((Shown::Wall, 1.));
                    cx.notify();
                    (s.arrival.outgoing(t, 1.), s.arrival.at(t).0)
                });
                let leaving_opacity = leaving_opacity.unwrap_or_else(|| {
                    unreachable!("{mode} leaving @{scale}x: leaving fade already ended at 30 ms")
                });
                assert!(
                    leaving_opacity > 0. && leaving_opacity < 1.,
                    "{mode} leaving @{scale}x: expected partial opacity, got {leaving_opacity}"
                );
                assert_eq!(
                    incoming_opacity, 0.,
                    "{mode} leaving @{scale}x: incoming page must still be hidden"
                );
                assert_faded_scene_clip(
                    &format!("{mode} leaving"),
                    scale,
                    ("library-header", "wall-scrolled"),
                    rest_bg,
                    leaving_opacity,
                    exact,
                    cx,
                );
                assert!(
                    shell.read_with(cx, |s, _| s.leaving.is_some()),
                    "{mode} leaving @{scale}x: leaving page should remain active after pinned draw"
                );

                // Arriving back on Library (from History) at a pinned 50 ms into ARRIVE_MS.
                let arriving_opacity = shell.update(cx, |s, cx| {
                    s.go(Tab::Library, cx);
                    let started = t - Duration::from_millis(120);
                    s.arrival.still = false;
                    s.arrival.started = started;
                    s.arrival.ready = Some(started);
                    s.leaving = None;
                    cx.notify();
                    s.arrival.at(t).0
                });
                assert!(
                    arriving_opacity > 0. && arriving_opacity < 1.,
                    "{mode} arriving @{scale}x: expected partial opacity, got {arriving_opacity}"
                );
                assert_faded_scene_clip(
                    &format!("{mode} arriving"),
                    scale,
                    ("library-header", "wall-scrolled"),
                    rest_bg,
                    arriving_opacity,
                    exact,
                    cx,
                );
            }

            // Advance past the 175 ms close slide before the next scale pass.
            wall.update(cx, |w, cx| w.toggle_filters(cx));
            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            });
            t += Duration::from_millis(190);
            clock.set(t);
            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            });
            assert_eq!(
                wall.read_with(cx, |w, _| w.filter_panel_width()),
                0.,
                "@{scale}x: filter drawer did not settle closed before next scale"
            );
        }
    }

    #[gpui::test]
    fn scrolled_artist_page_clips_records_below_banner_during_fades(cx: &mut gpui::TestAppContext) {
        use std::time::Duration;

        let lib = LibraryId::from(Id::from_bytes([62; 16]));
        let (state, fake) = setup_hub(lib, cx);
        let artist_id = Id::from_bytes([63; 16]);
        fake.edit(|s| {
            s.artists.insert(artist_id, "Scrolled Banner Artist".into());
        });

        let (shell, cx) = mount_hub_window(&state, cx);
        shell.update(cx, |s, cx| {
            s.launch = crate::launch::Stage::new(true, true, WallKind::Artists.name());
            cx.notify();
        });
        cx.update(|window, cx| {
            shell.update(cx, |s, cx| {
                s.open_artist(artist_id, "Scrolled Banner Artist".into(), window, cx);
            });
        });
        let artist = shell
            .read_with(cx, |s, _| match s.pages.current() {
                Page::Artist { artist, .. } => Some(artist.clone()),
                _ => None,
            })
            .unwrap_or_else(|| unreachable!("artist page open"));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !artist.read_with(cx, |a, _| a.ready()) {
            assert!(Instant::now() < deadline, "artist never loaded");
            cx.run_until_parked();
            std::thread::yield_now();
        }
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let scroll = artist.read_with(cx, |a, _| a.scroll.clone());
        let t = Instant::now() + Duration::from_secs(1);
        let _clock = crate::moves::PinGuard::at(t);
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            cx.simulate_scale_factor_change(scale);
            shell.update(cx, |s, cx| {
                s.arrival = crate::moves::Arrival::settled();
                s.leaving = None;
                cx.notify();
            });

            // Check expanded and fractional mid-collapse banner seams (exact 0 dp).
            for (name, target) in [("expanded", 0.), ("mid-collapse", 80.3)] {
                cx.update(|window, cx| {
                    let viewport = crate::wall::viewport_of(window).1;
                    scroll.update(cx, |s, cx| {
                        let cur = s.top();
                        s.jump(target - cur, viewport, cx);
                    });
                    window.refresh();
                    window.draw(cx).clear(cx);
                });
                let banner = cx
                    .debug_bounds("banner")
                    .unwrap_or_else(|| unreachable!("{name} @{scale}x: banner missing"));
                let clip_box = cx
                    .debug_bounds("artist-scrolled")
                    .unwrap_or_else(|| unreachable!("{name} @{scale}x: artist-scrolled missing"));
                let gap_dp = (f32::from(clip_box.top()) - f32::from(banner.bottom())) * scale;
                assert!(
                    gap_dp.abs() < 1e-3,
                    "{name} @{scale}x: clip top {:?} vs banner bottom {:?} ({gap_dp:.2} dp)",
                    clip_box.top(),
                    banner.bottom(),
                );
            }

            // Collapse banner so the first shelf of records straddles its bottom edge.
            cx.update(|window, cx| {
                let viewport = crate::wall::viewport_of(window).1;
                scroll.update(cx, |s, cx| {
                    let cur = s.top();
                    s.jump(260. - cur, viewport, cx);
                });
                window.refresh();
                window.draw(cx).clear(cx);
            });
            let rest_banner = cx
                .debug_bounds("banner")
                .unwrap_or_else(|| unreachable!("artist @{scale}x: rest banner missing"));
            let rest_bg = cx.update(|window, _| {
                header_quad(window.rendered_scene(), rest_banner.scale(scale))
                    .unwrap_or_else(|| unreachable!("artist @{scale}x: rest banner quad missing"))
                    .1
                    .background
            });
            assert!(
                rest_bg.as_solid().is_some_and(|c| (c.a - 1.).abs() < 1e-3),
                "artist @{scale}x: expected opaque rest banner bg, got {rest_bg:?}"
            );

            // Leaving Artist page at a pinned 30 ms into LEAVE_MS.
            let (leaving_opacity, incoming_opacity) = shell.update(cx, |s, cx| {
                s.go(Tab::History, cx);
                let started = t - Duration::from_millis(30);
                s.arrival.still = false;
                s.arrival.started = started;
                s.arrival.ready = Some(started);
                s.leaving = Some((Shown::Artist(artist.clone()), 1.));
                cx.notify();
                (s.arrival.outgoing(t, 1.), s.arrival.at(t).0)
            });
            let leaving_opacity = leaving_opacity.unwrap_or_else(|| {
                unreachable!("artist leaving @{scale}x: leaving fade already ended at 30 ms")
            });
            assert!(
                leaving_opacity > 0. && leaving_opacity < 1.,
                "artist leaving @{scale}x: expected partial leaving opacity, got {leaving_opacity}"
            );
            assert_eq!(
                incoming_opacity, 0.,
                "artist leaving @{scale}x: incoming page must still be hidden"
            );
            assert_faded_scene_clip(
                "artist leaving",
                scale,
                ("banner", "artist-scrolled"),
                rest_bg,
                leaving_opacity,
                true,
                cx,
            );
            assert!(
                shell.read_with(cx, |s, _| s.leaving.is_some()),
                "artist leaving @{scale}x: leaving page should remain active after pinned draw"
            );

            // Returning Back to scrolled Artist page at a pinned 50 ms into ARRIVE_MS.
            let arriving_opacity = cx.update(|window, cx| {
                shell.update(cx, |s, cx| {
                    s.back(window, cx);
                    let started = t - Duration::from_millis(120);
                    s.arrival.still = false;
                    s.arrival.started = started;
                    s.arrival.ready = Some(started);
                    s.leaving = None;
                    cx.notify();
                    s.arrival.at(t).0
                })
            });
            assert!(
                arriving_opacity > 0. && arriving_opacity < 1.,
                "artist arriving @{scale}x: expected partial opacity, got {arriving_opacity}"
            );
            assert_faded_scene_clip(
                "artist arriving",
                scale,
                ("banner", "artist-scrolled"),
                rest_bg,
                arriving_opacity,
                true,
                cx,
            );
        }
    }
}

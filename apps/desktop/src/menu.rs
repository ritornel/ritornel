//! The system's own context menu on a tile ("Queue, context menus, and
//! Settings" in docs/internals/desktop.md): a record's, Play Next, Play
//! Last | Play, Shuffle | Go to Artist, each played through the player.
//! While it is open the tile wears its ring.
//!
//! GPUI has no context menu of the system's (Zed draws its own); the
//! system's is `platform::pop_up_menu`.
//!
//! Context menus cover songs, Up next entries, the playing track, records,
//! and artists. Each place opens its own with `popup`, and the thing it is
//! on is marked while it is open, the mark fading in and out (`Marked`).

use std::sync::Arc;

use gpui::{App, Bounds, Context, Global, Pixels, Point, Window};
use ritornel_contract::{AlbumRef, Credit, Id, PlayContext, PlaySource, QueuePlace, TrackSummary};

use crate::platform::MenuItem;

use crate::player::{Doing, Many};
use crate::wall::{Subject, TileRow, Wall};

pub(crate) const RECORD: &[Option<&str>] = &[
    Some("Play Next"),
    Some("Play Last"),
    None,
    Some("Play"),
    Some("Shuffle"),
    None,
    Some("Go to Artist"),
];

/// An artist's context menu.
pub(crate) const ARTIST: &[Option<&str>] = &[
    Some("Play Next"),
    Some("Play Last"),
    None,
    Some("Play"),
    Some("Shuffle"),
];

/// Does what a tile's menu item says.
pub(crate) fn act(wall: &mut Wall, row: &TileRow, item: &str, cx: &mut Context<Wall>) {
    if item == "Go to Artist" {
        if let Some(artist) = row.artist_id {
            cx.emit(crate::wall::OpenArtist {
                artist,
                name: row.artist.clone(),
            });
        }
        return;
    }
    let Some(doing) = Doing::named(item) else {
        return;
    };
    let many = match row.destination() {
        Subject::Song(_) => return,
        Subject::Album(album) => Many::Record {
            album,
            name: row.title.to_string(),
        },
        Subject::Artist(id) => Many::Artist {
            id,
            name: row.title.to_string(),
        },
    };
    wall.player
        .update(cx, |player, cx| player.many(many, doing, cx));
}

pub(crate) fn record_menu(
    wall: &mut Wall,
    row: Arc<TileRow>,
    at: Point<Pixels>,
    window: &mut Window,
    cx: &mut Context<Wall>,
) {
    wall.menu_open = Some(row.subject);
    cx.notify();
    let opened_net = wall.session_net();
    let wall = cx.entity().downgrade();
    let handle = window.window_handle();
    let items = if row.round { ARTIST } else { RECORD };
    // After the frame that draws the ring.
    window.on_next_frame(move |_, cx| {
        cx.spawn(async move |cx| {
            let chosen = crate::platform::pop_up_menu(handle, plain(items), None, at, 0., cx).await;
            let item = chosen.and_then(|index| items.iter().flatten().nth(index).copied());
            let _ = wall.update(cx, |wall, cx| {
                wall.menu_open = None;
                cx.notify();
                let same_session =
                    same_menu_session(opened_net.as_ref(), wall.session_net().as_ref());
                if !wall.is_stale()
                    && same_session
                    && let Some(item) = item
                {
                    act(wall, &row, item, cx);
                }
            });
        })
        .detach();
    });
}

/// The system's pop-up of `items` at `at` in the window, `checked` ticked
/// and under the pointer, as a pop-up button's menu opens: the index chosen,
/// or `None`. Linux and Windows draw the menu in the app.
pub(crate) async fn choose(
    window: gpui::AnyWindowHandle,
    items: Vec<String>,
    checked: Option<usize>,
    at: Point<Pixels>,
    cx: &mut gpui::AsyncApp,
) -> Option<usize> {
    let items = items
        .into_iter()
        .enumerate()
        .map(|(index, title)| MenuItem::Action {
            title,
            enabled: true,
            checked: checked == Some(index),
        })
        .collect();
    crate::platform::pop_up_menu(window, items, checked, at, 0., cx).await
}

/// A tile's items as the system's menu takes them.
fn plain(items: &[Option<&str>]) -> Vec<MenuItem> {
    items
        .iter()
        .map(|item| match item {
            None => MenuItem::Separator,
            Some(title) => MenuItem::Action {
                title: (*title).to_owned(),
                enabled: true,
                checked: false,
            },
        })
        .collect()
}

/// What an item does, once chosen and the menu has closed.
pub(crate) type Run = Box<dyn FnOnce(&mut Window, &mut App)>;

/// One line of a menu.
pub(crate) enum Entry {
    Separator,
    Action {
        text: String,
        enabled: bool,
        checked: bool,
        run: Run,
    },
    Sub {
        text: String,
        items: Vec<Option<Entry>>,
    },
}

/// An item that does `run`.
pub(crate) fn item(text: &str, run: impl FnOnce(&mut Window, &mut App) + 'static) -> Option<Entry> {
    Some(Entry::Action {
        text: text.to_owned(),
        enabled: true,
        checked: false,
        run: Box::new(run),
    })
}

pub(crate) const SEPARATOR: Option<Entry> = Some(Entry::Separator);

/// The entries that apply, with no separator at either end or two together
/// (`tidy`).
fn tidy(entries: Vec<Option<Entry>>) -> Vec<Entry> {
    let mut kept: Vec<Entry> = Vec::new();
    for entry in entries.into_iter().flatten() {
        if matches!(entry, Entry::Separator)
            && kept
                .last()
                .is_none_or(|last| matches!(last, Entry::Separator))
        {
            continue;
        }
        kept.push(entry);
    }
    if kept
        .last()
        .is_some_and(|last| matches!(last, Entry::Separator))
    {
        kept.pop();
    }
    kept
}

/// The system's items for `entries`, and what each action does, in the
/// order the menu numbers them.
fn native(entries: Vec<Entry>, runs: &mut Vec<Option<Run>>) -> Vec<MenuItem> {
    entries
        .into_iter()
        .map(|entry| match entry {
            Entry::Separator => MenuItem::Separator,
            Entry::Action {
                text,
                enabled,
                checked,
                run,
            } => {
                runs.push(Some(run));
                MenuItem::Action {
                    title: text,
                    enabled,
                    checked,
                }
            }
            Entry::Sub { text, items } => MenuItem::Submenu {
                title: text,
                items: native(tidy(items), runs),
            },
        })
        .collect()
}

/// The thing whose menu is open, or was last: its mark comes in while the
/// menu is open and fades out after (`data-menu-open`, `--menu-in`,
/// `--menu-out`).
#[derive(Default)]
pub(crate) struct Marked {
    key: Option<String>,
    since: Option<std::time::Instant>,
    open: bool,
}

impl Global for Marked {}

pub(crate) fn is_open(key: &str, cx: &App) -> bool {
    cx.try_global::<Marked>()
        .is_some_and(|m| m.open && m.key.as_deref() == Some(key))
}

const MARK_IN_MS: f32 = crate::theme::motion::MEDIUM_MS;
const MARK_OUT_MS: f32 = crate::theme::motion::SETTLE_MS;

/// How strongly the thing `key` names is marked now, from 0 to 1. While the
/// mark moves, the window draws again.
pub(crate) fn mark(key: &str, window: &mut Window, cx: &App) -> f32 {
    marked(window, cx)
        .filter(|(marked, _)| marked == key)
        .map_or(0., |(_, shown)| shown)
}

/// The thing marked now and how strongly, if any is.
pub(crate) fn marked(window: &mut Window, cx: &App) -> Option<(String, f32)> {
    let marked = cx.try_global::<Marked>()?;
    let (key, since) = (marked.key.clone()?, marked.since?);
    if crate::platform::reduce_motion() {
        return marked.open.then_some((key, 1.));
    }
    let ms = crate::moves::since(since, std::time::Instant::now());
    let (t, shown) = if marked.open {
        let t = crate::moves::progress(ms, MARK_IN_MS);
        (t, crate::moves::ease_out(t))
    } else {
        let t = crate::moves::progress(ms, MARK_OUT_MS);
        (t, 1. - crate::moves::ease_out(t))
    };
    if t < 1. {
        window.request_animation_frame();
    }
    (shown > 0.).then_some((key, shown))
}

/// The menu's fill, `--menu-fill`, as strong as the mark is.
pub(crate) fn fill(shown: f32) -> gpui::Rgba {
    let fill = crate::theme::fill2();
    gpui::Rgba {
        a: fill.a * shown,
        ..fill
    }
}

/// Action index of the first checked top-level item, matching the platform
/// menu's numbering (which skips separators and counts actions inside submenus).
pub(crate) fn checked_action(items: &[MenuItem]) -> Option<usize> {
    fn count(items: &[MenuItem]) -> usize {
        items
            .iter()
            .map(|item| match item {
                MenuItem::Separator => 0,
                MenuItem::Action { .. } => 1,
                MenuItem::Submenu { items, .. } => count(items),
            })
            .sum()
    }
    let mut index = 0;
    for item in items {
        match item {
            MenuItem::Separator => {}
            MenuItem::Action { checked, .. } => {
                if *checked {
                    return Some(index);
                }
                index += 1;
            }
            MenuItem::Submenu { items, .. } => index += count(items),
        }
    }
    None
}

struct Placement {
    under: Option<usize>,
    at: Point<Pixels>,
    min_width: f32,
}

fn prepare(entries: Vec<Option<Entry>>) -> Option<(Vec<MenuItem>, Vec<Option<Run>>)> {
    let entries = tidy(entries);
    if entries.is_empty() {
        return None;
    }
    let mut runs = Vec::new();
    let items = native(entries, &mut runs);
    Some((items, runs))
}

/// Pops up `entries` at `at` in the window, the thing `key` names marked
/// while it is open (`popup` and `menu`). Opened after the frame that
/// draws the mark; the item chosen runs once it has closed.
pub(crate) fn popup(
    key: String,
    entries: Vec<Option<Entry>>,
    at: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((items, runs)) = prepare(entries) else {
        return;
    };
    let at = Placement {
        under: None,
        at,
        min_width: 0.,
    };
    present_menu(key, items, runs, at, window, cx);
}

pub(crate) struct PreparedSelect {
    pub items: Vec<MenuItem>,
    pub runs: Vec<Option<Run>>,
    pub checked: Option<usize>,
}

pub(crate) fn prepare_select(entries: Vec<Option<Entry>>) -> Option<PreparedSelect> {
    let (items, mut runs) = prepare(entries)?;
    let checked = checked_action(&items);
    if let Some(slot) = checked.and_then(|index| runs.get_mut(index)) {
        *slot = None;
    }
    Some(PreparedSelect {
        items,
        runs,
        checked,
    })
}

/// Pops up `entries` anchored to a `Select` control's measured `bounds`,
/// aligning its checked item over the control, matching at least the control's
/// width, and dismissing any active transient popover first. Choosing the
/// already-checked item closes the menu without running its callback.
pub(crate) fn select(
    key: impl Into<String>,
    entries: Vec<Option<Entry>>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    ritornel_ui::OverlayHost::dismiss(window, cx);
    let Some(prepared) = prepare_select(entries) else {
        return;
    };
    let at = Placement {
        under: prepared.checked,
        at: crate::controls::menu_anchor(
            bounds,
            window.viewport_size(),
            prepared.checked.is_some(),
        ),
        min_width: f32::from(bounds.size.width),
    };
    present_menu(key.into(), prepared.items, prepared.runs, at, window, cx);
}

fn present_menu(
    key: String,
    items: Vec<MenuItem>,
    mut runs: Vec<Option<Run>>,
    place: Placement,
    window: &mut Window,
    cx: &mut App,
) {
    crate::debug(format_args!("menu: {key}: {}", described(&items)));
    let opened_session = current_session(cx);
    let close_key = key.clone();
    cx.set_global(Marked {
        key: Some(key),
        since: Some(std::time::Instant::now()),
        open: true,
    });
    window.refresh();
    let handle = window.window_handle();
    window.on_next_frame(move |_, cx| {
        cx.spawn(async move |cx| {
            let chosen = crate::platform::pop_up_menu(
                handle,
                items,
                place.under,
                place.at,
                place.min_width,
                cx,
            )
            .await;
            let run = chosen
                .and_then(|index| runs.get_mut(index))
                .and_then(Option::take);
            let _ = handle.update(cx, |_, window, cx| {
                let marked = cx.global_mut::<Marked>();
                if marked.key.as_deref() == Some(close_key.as_str()) {
                    marked.open = false;
                    marked.since = Some(std::time::Instant::now());
                    window.refresh();
                }
                let same_session =
                    same_menu_session(opened_session.as_ref(), current_session(cx).as_ref());
                if same_session && let Some(run) = run {
                    run(window, cx);
                }
            });
        })
        .detach();
    });
}

/// Whether `now` is still the same live client connection and library as when
/// a context menu opened. Compares `Arc<Client>` rather than `Arc<Net>` so
/// ordinary status restatements (`Link::restate`) keep menu actions working.
fn same_menu_session(
    opened: Option<&Arc<crate::net::Net>>,
    now: Option<&Arc<crate::net::Net>>,
) -> bool {
    opened.is_none_or(|opened| {
        now.is_some_and(|now| {
            Arc::ptr_eq(&opened.client, &now.client)
                && !crate::net::library_switched(opened.holds, opened.library_id, now)
        })
    })
}

fn current_session(cx: &App) -> Option<Arc<crate::net::Net>> {
    cx.try_global::<AppLink>()?.0.read(cx).net()
}

/// The app's `Link` entity, read by context menus without re-entering `Shell`.
pub(crate) struct AppLink(pub gpui::Entity<crate::link::Link>);

impl Global for AppLink {}

/// The window's shell, for an item that opens a page.
pub(crate) struct Here(pub gpui::WeakEntity<crate::shell::Shell>);

impl Global for Here {}

/// The app-level player, kept alive across main-window closes on macOS so the
/// menu bar and Dock menu keep acting when no main window is open.
pub(crate) struct AppPlayer(pub gpui::Entity<crate::player::Player>);

impl Global for AppPlayer {}

fn shell(cx: &App) -> Option<gpui::Entity<crate::shell::Shell>> {
    cx.try_global::<Here>()?.0.upgrade()
}

/// Where the window says something for a moment.
pub(crate) fn notices(cx: &App) -> Option<gpui::Entity<crate::notices::Notices>> {
    shell(cx).map(|shell| shell.read(cx).notices.clone())
}

pub(crate) fn player(cx: &App) -> Option<gpui::Entity<crate::player::Player>> {
    shell(cx)
        .map(|shell| shell.read(cx).player.clone())
        .or_else(|| cx.try_global::<AppPlayer>().map(|app| app.0.clone()))
}

/// A record by its release, as a page opens it.
pub(crate) fn release_row(
    release: Id,
    title: Option<String>,
    credit: Option<Credit>,
    art: Option<Id>,
    year: Option<i64>,
) -> Arc<TileRow> {
    Arc::new(TileRow::of_album(ritornel_contract::AlbumTile {
        play_count: None,
        album: AlbumRef::Release { id: release.into() },
        shown_release_id: Some(release.into()),
        title,
        artist_credit: credit,
        year,
        track_count: 0,
        duration_ms: 0,
        version_count: 0,
        image_id: art.map(Into::into),
        quality: None,
    }))
}

fn go_to_album(release: Option<Id>, title: Option<String>, art: Option<Id>) -> Option<Entry> {
    let release = release?;
    item("Go to Album", move |window, cx| {
        if let Some(shell) = shell(cx) {
            let row = release_row(release, title, None, art, None);
            shell.update(cx, |shell, cx| {
                shell.open_album(row, None, None, window, cx)
            });
        }
    })
}

fn go_to_artist(credit: Option<&Credit>) -> Option<Entry> {
    let credit = credit?;
    let artist = *credit.artist_ids.first()?;
    let name: gpui::SharedString = credit.text.clone().into();
    item("Go to Artist", move |window, cx| {
        if let Some(shell) = shell(cx) {
            shell.update(cx, |shell, cx| {
                shell.open_artist(artist.into(), name, window, cx)
            });
        }
    })
}

/// A song of a list, as its row has it.
pub(crate) struct Song {
    pub appearance: Id,
    pub title: Option<String>,
    pub release: Option<Id>,
    pub album_title: Option<String>,
    pub credit: Option<Credit>,
    pub art: Option<Id>,
    pub context: Option<PlayContext>,
}

/// A song of a list: what its row's double-click and + do, and the way to
/// its album and artist. A double-click already plays a song, so queueing
/// it leads.
pub(crate) fn song_menu(song: Song, play: Run) -> Vec<Option<Entry>> {
    let add = |place: QueuePlace| {
        let (id, title, context) = (song.appearance, song.title.clone(), song.context);
        move |_: &mut Window, cx: &mut App| {
            if let Some(player) = player(cx) {
                let name = format!("“{}”", title.as_deref().unwrap_or("Untitled"));
                player
                    .update(cx, |player, cx| {
                        player.add(
                            PlaySource::Tracks {
                                track_ids: vec![id.into()],
                            },
                            place,
                            name,
                            context,
                            cx,
                        )
                    })
                    .detach();
            }
        }
    };
    let context = song.context;
    let on_album = context.is_some_and(|context| {
        context.kind() == ritornel_contract::ContextKind::Album
            && context.reference().is_some()
            && context.reference() == song.release
    });
    let first_artist = song
        .credit
        .as_ref()
        .and_then(|credit| credit.artist_ids.first().copied());
    let on_artist = context.is_some_and(|context| {
        context.kind() == ritornel_contract::ContextKind::Artist
            && context.reference().is_some()
            && context.reference() == first_artist.map(Into::into)
    });
    vec![
        item("Play Next", add(QueuePlace::Next)),
        item("Play Last", add(QueuePlace::End)),
        SEPARATOR,
        Some(Entry::Action {
            text: "Play".to_owned(),
            enabled: true,
            checked: false,
            run: play,
        }),
        SEPARATOR,
        (!on_album)
            .then(|| go_to_album(song.release, song.album_title.clone(), song.art))
            .flatten(),
        (!on_artist)
            .then(|| go_to_artist(song.credit.as_ref()))
            .flatten(),
    ]
}

/// Opens the page of the artist of a track the queue holds. The queue
/// names them only in words, so the track is found on its album, which
/// credits it.
fn open_artist_of(track: &TrackSummary, window: &mut Window, cx: &mut App) {
    let (Some(release), Some(shell)) = (track.release_id, shell(cx)) else {
        return;
    };
    let Some(net) = shell.read(cx).net(cx) else {
        return;
    };
    let appearance = track.track_id;
    let named = track.artist.clone();
    let handle = window.window_handle();
    let client = Arc::clone(&net.client);
    let asked = net.rt().spawn(async move {
        let params = ritornel_contract::AlbumGetParams {
            album: AlbumRef::Release { id: release },
        };
        client
            .call::<ritornel_contract::methods::AlbumsGet>(&params)
            .await
    });
    cx.spawn(async move |cx| {
        // The album has gone since the song was queued: there is nowhere to go.
        let Ok(Ok(album)) = asked.await else { return };
        let credit = album
            .tracks
            .iter()
            .find(|song| song.track_id == appearance)
            .and_then(|song| song.artist_credit.clone())
            .or(album.tile.artist_credit);
        let Some(artist) = credit
            .as_ref()
            .and_then(|credit| credit.artist_ids.first().copied())
        else {
            return;
        };
        let name = credit
            .map(|credit| credit.text)
            .or(named)
            .unwrap_or_default();
        let _ = handle.update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_artist(artist.into(), name.into(), window, cx)
            });
        });
    })
    .detach();
}

fn track_places(track: &TrackSummary) -> [Option<Entry>; 2] {
    let of = track.clone();
    [
        go_to_album(
            track.release_id.map(Into::into),
            track.album.clone(),
            track.image_id.map(Into::into),
        ),
        track.release_id.and_then(|_| {
            item("Go to Artist", move |window, cx| {
                open_artist_of(&of, window, cx)
            })
        }),
    ]
}

/// An entry of Up next, and whether it already plays next, or last. It is
/// already in Up next, so playing it now leads.
pub(crate) fn entry_menu(
    entry: Id,
    track: &TrackSummary,
    first: bool,
    last: bool,
    cx: &App,
) -> Vec<Option<Entry>> {
    let Some(player) = player(cx) else {
        return Vec::new();
    };
    let doing = |doing: fn(&mut crate::player::Player, Id, &mut Context<crate::player::Player>)| {
        let player = player.clone();
        move |_: &mut Window, cx: &mut App| player.update(cx, |player, cx| doing(player, entry, cx))
    };
    let moving = |place: QueuePlace, enabled: bool, text: &str| {
        let player = player.clone();
        Some(Entry::Action {
            text: text.to_owned(),
            enabled,
            checked: false,
            run: Box::new(move |_, cx| {
                player.update(cx, |player, cx| player.move_entries(vec![entry], place, cx));
            }),
        })
    };
    let mut entries = vec![
        item(
            "Play Now",
            doing(|player, entry, cx| player.jump(entry, cx)),
        ),
        SEPARATOR,
        moving(QueuePlace::Next, !first, "Play Next"),
        moving(QueuePlace::End, !last, "Play Last"),
        item(
            "Remove from Up Next",
            doing(|player, entry, cx| player.remove(entry, cx)),
        ),
        SEPARATOR,
    ];
    entries.extend(track_places(track));
    entries
}

/// The Rating submenu choices (`★★★★★` through `★`, then `None`), with the
/// checkmark matching [`crate::player::stars_of`] (including Last.fm loves).
pub(crate) fn rating_choices(
    own: Option<u32>,
    loved: bool,
) -> [(&'static str, Option<u32>, bool); 6] {
    let shown = crate::player::stars_of(own, loved);
    [
        ("★★★★★", Some(100), shown == 5),
        ("★★★★", Some(80), shown == 4),
        ("★★★", Some(60), shown == 3),
        ("★★", Some(40), shown == 2),
        ("★", Some(20), shown == 1),
        ("None", None, shown == 0),
    ]
}

/// The song playing, in the player bar and at the head of Up next: where
/// it is from, and its stars.
pub(crate) fn now_menu(track: &TrackSummary, cx: &App) -> Vec<Option<Entry>> {
    let mut entries: Vec<Option<Entry>> = track_places(track).into_iter().collect();
    entries.push(SEPARATOR);
    if let (Some(recording), Some(player)) = (track.recording_id, player(cx))
        && player.read(cx).can_rate()
    {
        let own = player.read(cx).own(recording.into(), track.rating, None);
        let [stars @ .., none] = rating_choices(own, track.loved);
        let entry = |(text, to, checked): (&str, Option<u32>, bool)| {
            let player = player.clone();
            Some(Entry::Action {
                text: text.to_owned(),
                enabled: true,
                checked,
                run: Box::new(move |_, cx| {
                    player.update(cx, |player, cx| player.rate(recording.into(), to, cx));
                }),
            })
        };
        let mut items: Vec<Option<Entry>> = stars.into_iter().map(entry).collect();
        items.push(SEPARATOR);
        items.push(entry(none));
        entries.push(Some(Entry::Sub {
            text: "Rating".to_owned(),
            items,
        }));
    }
    entries
}

/// What a thing of many songs is played and queued through. Play and
/// Shuffle are a click away on the page it opens, so queueing it leads.
fn many_menu(many: Many) -> Vec<Option<Entry>> {
    let doing = |doing: Doing| {
        let many = many.clone();
        move |_: &mut Window, cx: &mut App| {
            if let Some(player) = player(cx) {
                player.update(cx, |player, cx| player.many(many, doing, cx));
            }
        }
    };
    vec![
        item("Play Next", doing(Doing::Next)),
        item("Play Last", doing(Doing::Last)),
        SEPARATOR,
        item("Play", doing(Doing::Play)),
        item("Shuffle", doing(Doing::Shuffle)),
    ]
}

/// A record, on a page or as the album's own cover. Go to Artist is left
/// out on that artist's page.
pub(crate) fn record_entries(
    album: AlbumRef,
    title: &str,
    credit: Option<&Credit>,
    cx: &App,
) -> Vec<Option<Entry>> {
    let here = shell(cx).and_then(|shell| shell.read(cx).artist_here(cx));
    let first = credit.and_then(|credit| credit.artist_ids.first().copied());
    let mut entries = many_menu(Many::Record {
        album,
        name: title.to_owned(),
    });
    entries.push(SEPARATOR);
    if here.is_none() || here != first.map(Into::into) {
        entries.push(go_to_artist(credit));
    }
    entries
}

/// The whole artist banner opens both choices, even with neither picture set.
pub(crate) fn artist_pictures(
    artist: ritornel_contract::ArtistId,
    at: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(shell) = shell(cx) {
        let artwork = shell.read(cx).artwork.clone();
        let entries = crate::artwork::Artwork::artist_menu(artwork, artist, cx);
        popup(format!("artist-pictures:{artist}"), entries, at, window, cx);
    }
}

/// Only the cover on the album page offers cover choices.
pub(crate) fn cover_entries(
    album: AlbumRef,
    release: ritornel_contract::ReleaseId,
    title: &str,
    credit: Option<&Credit>,
    cx: &App,
) -> Vec<Option<Entry>> {
    let mut entries = record_entries(album, title, credit, cx);
    if let Some(shell) = shell(cx) {
        let artwork = shell.read(cx).artwork.clone();
        crate::artwork::Artwork::cover_menu(artwork, release, &mut entries, cx);
    }
    entries
}

/// How strongly `key` is marked, from what a page read as it began to draw.
pub(crate) fn strength(menued: Option<&(String, f32)>, key: &str) -> f32 {
    menued
        .filter(|(marked, _)| marked == key)
        .map_or(0., |(_, shown)| *shown)
}

/// The menu's ring round a cover `side` points with corners of `radius`
/// (`--menu-ring`: the page's colour for 2 points, then the accent at 55%
/// for 1.5), as strong as the mark is.
pub(crate) fn ring(side: f32, radius: f32, shown: f32) -> gpui::Div {
    use gpui::{Styled, px};
    gpui::div()
        .absolute()
        .top(px(-3.5))
        .left(px(-3.5))
        .size(px(side + 7.))
        .rounded(px(radius + 3.5))
        .border(px(1.5))
        .border_color(crate::theme::mix(
            crate::theme::acc(),
            crate::theme::bg(),
            0.45,
        ))
        .opacity(shown)
}

/// The key a record's mark goes by.
pub(crate) fn record_key(album: AlbumRef) -> String {
    format!("record:{}", album.id())
}

/// Opens a record's menu on a right-click on `element`.
pub(crate) fn on_record<E: gpui::InteractiveElement>(
    element: E,
    tile: &ritornel_contract::AlbumTile,
) -> E {
    let album = tile.album;
    let title = tile.title.clone().unwrap_or_else(|| "Untitled".to_owned());
    let credit = tile.artist_credit.clone();
    element.on_mouse_down(gpui::MouseButton::Right, move |event, window, cx| {
        cx.stop_propagation();
        let entries = record_entries(album, &title, credit.as_ref(), cx);
        popup(record_key(album), entries, event.position, window, cx);
    })
}

/// A menu's items in a line, for the trace: `Play Next, Play Last | Rating (★★★★★, …)`.
fn described(items: &[MenuItem]) -> String {
    items
        .iter()
        .map(|item| match item {
            MenuItem::Separator => "|".to_owned(),
            MenuItem::Action {
                title,
                enabled,
                checked,
            } => format!(
                "{}{title}{}",
                if *checked { "✓" } else { "" },
                if *enabled { "" } else { " (off)" }
            ),
            MenuItem::Submenu { title, items } => format!("{title} ({})", described(items)),
        })
        .collect::<Vec<_>>()
        .join(", ")
        .replace(", |, ", " | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(entries: Vec<Option<Entry>>) -> Vec<String> {
        let mut runs = Vec::new();
        native(tidy(entries), &mut runs)
            .iter()
            .map(|item| match item {
                MenuItem::Separator => "|".to_owned(),
                MenuItem::Action { title, .. } | MenuItem::Submenu { title, .. } => title.clone(),
            })
            .collect()
    }

    #[test]
    fn what_does_not_apply_is_left_out() {
        let menu = vec![
            item("Play", |_, _| {}),
            None,
            item("Go to Album", |_, _| {}),
        ];
        assert_eq!(titles(menu), ["Play", "Go to Album"]);
    }

    #[test]
    fn no_separator_at_either_end_or_two_together() {
        let menu = vec![
            SEPARATOR,
            item("Play", |_, _| {}),
            SEPARATOR,
            None,
            SEPARATOR,
            item("Go to Album", |_, _| {}),
            SEPARATOR,
        ];
        assert_eq!(titles(menu), ["Play", "|", "Go to Album"]);
        assert_eq!(
            titles(vec![item("Play", |_, _| {}), SEPARATOR, None]),
            ["Play"]
        );
        assert!(titles(vec![SEPARATOR, None]).is_empty());
    }

    #[test]
    fn a_submenus_actions_are_numbered_where_it_stands() {
        let menu = vec![
            item("Go to Album", |_, _| {}),
            Some(Entry::Sub {
                text: "Rating".to_owned(),
                items: vec![item("★★", |_, _| {}), SEPARATOR, item("None", |_, _| {})],
            }),
            item("After", |_, _| {}),
        ];
        let mut runs = Vec::new();
        let items = native(tidy(menu), &mut runs);
        assert_eq!(runs.len(), 4);
        assert_eq!(described(&items), "Go to Album, Rating (★★ | None), After");
    }

    #[test]
    fn prepare_select_drops_callback_only_for_already_checked_action() {
        let entries = vec![
            Some(Entry::Action {
                text: "Note".to_owned(),
                enabled: false,
                checked: false,
                run: Box::new(|_, _| {}),
            }),
            SEPARATOR,
            Some(Entry::Action {
                text: "Ask first".to_owned(),
                enabled: true,
                checked: true,
                run: Box::new(|_, _| {}),
            }),
            Some(Entry::Action {
                text: "Fill".to_owned(),
                enabled: true,
                checked: false,
                run: Box::new(|_, _| {}),
            }),
        ];
        let prepared = prepare_select(entries).unwrap_or_else(|| unreachable!("non-empty menu"));
        assert_eq!(prepared.checked, Some(1));
        assert_eq!(described(&prepared.items), "Note (off) | ✓Ask first, Fill");
        assert!(
            prepared.runs.get(1).is_some_and(Option::is_none),
            "checked action callback must be cleared"
        );
        assert!(
            prepared.runs.get(2).is_some_and(Option::is_some),
            "unchecked action callback must remain"
        );
    }

    #[test]
    fn same_menu_session_survives_status_restatement_but_rejects_disconnect_or_switch() {
        let client = {
            let (send, _calls) = tokio::sync::mpsc::channel::<String>(1);
            let (_answers, receive) = tokio::sync::mpsc::channel(1);
            let _rt = crate::net::rt().enter();
            Arc::new(ritornel_client::Client::over_memory(send, receive))
        };
        let other_client = {
            let (send, _calls) = tokio::sync::mpsc::channel::<String>(1);
            let (_answers, receive) = tokio::sync::mpsc::channel(1);
            let _rt = crate::net::rt().enter();
            Arc::new(ritornel_client::Client::over_memory(send, receive))
        };
        let lib1 = ritornel_contract::LibraryId::from(Id::from_bytes([1; 16]));
        let lib2 = ritornel_contract::LibraryId::from(Id::from_bytes([2; 16]));
        let opened =
            Arc::new(crate::net::Net::satellite(Arc::clone(&client), true).with_library_id(lib1));
        // Restatement wraps the same Client in a fresh Arc<Net>.
        let restated =
            Arc::new(crate::net::Net::satellite(Arc::clone(&client), true).with_library_id(lib1));
        assert!(same_menu_session(Some(&opened), Some(&restated)));
        // Disconnecting invalidates the menu.
        assert!(!same_menu_session(Some(&opened), None));
        // A different connection invalidates the menu.
        let reconnected =
            Arc::new(crate::net::Net::satellite(other_client, true).with_library_id(lib1));
        assert!(!same_menu_session(Some(&opened), Some(&reconnected)));
        // Switching libraries on the same connection invalidates the menu.
        let switched = Arc::new(crate::net::Net::satellite(client, true).with_library_id(lib2));
        assert!(!same_menu_session(Some(&opened), Some(&switched)));
    }

    #[gpui::test]
    fn now_menu_gates_rating_submenu_on_library_write(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        cx.executor().allow_parking();
        let _rt = crate::net::rt().enter();
        let (send, _calls) = tokio::sync::mpsc::channel::<String>(4);
        let (_answers, receive) = tokio::sync::mpsc::channel::<String>(4);
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let link = cx.update(crate::link::unlinked);
        let state = cx.update(|cx| crate::shell::AppState::new(link.clone(), cx));
        let wall =
            cx.new(|cx| crate::wall::Wall::new(state.link.clone(), state.player.clone(), cx));
        let (_shell, cx) =
            cx.add_window_view(|window, cx| crate::shell::Shell::new(state, wall, window, cx));
        let track: TrackSummary = serde_json::from_value(serde_json::json!({
            "trackId": ritornel_contract::TrackId::from(Id::from_bytes([1; 16])),
            "recordingId": ritornel_contract::RecordingId::from(Id::from_bytes([2; 16])),
            "title": "Song",
            "artist": "Artist",
            "loved": false
        }))
        .unwrap_or_else(|e| unreachable!("{e}"));

        let has_rating = |cx: &mut gpui::VisualTestContext| {
            let entries = cx.update(|_, cx| now_menu(&track, cx));
            let mut runs = Vec::new();
            let items = native(tidy(entries), &mut runs);
            items
                .iter()
                .any(|item| matches!(item, MenuItem::Submenu { title, .. } if title == "Rating"))
        };

        let mut ro = crate::net::Net::satellite(Arc::clone(&client), true);
        ro.changes_library = false;
        link.update(cx, |_, cx| {
            cx.emit(crate::link::LinkEvent::Restated(Arc::new(ro)));
        });
        assert!(
            !has_rating(cx),
            "read-only session must omit Rating submenu"
        );

        let rw = crate::net::Net::satellite(client, true);
        link.update(cx, |_, cx| {
            cx.emit(crate::link::LinkEvent::Restated(Arc::new(rw)));
        });
        assert!(
            has_rating(cx),
            "writable session must include Rating submenu"
        );
    }
}

//! A short script for checking by eye, run inside the app with no input
//! from the system: `--script "wait 1500; shot a.png; jump 40000; wait 400;
//! shot b.png; quit"`. Steps:
//!
//! - `wait <ms>`
//! - `shot <path>`: a picture of the window alone
//! - `jump <points>`: scroll the page by that much at once (wakes the overlay
//!   scrollbar; wait >1.2 s after a jump before `shot` if capturing an idle frame)
//! - `pull <points>`: pull the wall with a touchpad, held; `lift`: let go
//! - `open <index>`: click the tile of that row (it must be drawn)
//! - `type <text>`: each character a key; `key <name>`: one key, as `down` or `cmd-down`
//! - `wall artists [name|plays]`, `wall albums <artist|title|year|added|plays>` or
//!   `wall songs <title|album|plays>`: as the controls choose
//! - `display <grid|compact grid|list|compact list>`: choose the collection layout
//! - `tab <name>`: go to a tab, as clicking it does
//! - `back`; `up`: the banner's way back, on an album's page or an artist's;
//!   `record <n>`: a click on the nth record of the page open
//! - `goto <title>`: open the record of that title exactly, as a click on it would;
//!   `artist <name>`: the artist of that name
//! - `album play`, `album shuffle`, `album row <n>` (a double-click on it),
//!   `album next <n>` (its +) or `album rate <n> <stars>`: on the album page open
//! - `point <across> <down>`: hold the pointer over History's river there,
//!   as shares of the window; `hold <n>`: open History's nth active year from the end;
//!   `history <all|year|step -1|step 1|lens plays|lens days|expand artists|albums|songs|leave>`
//! - `back`; `forward`
//! - `size <w>x<h>`: resize the window
//! - `menu <index>`: open that tile's context menu; `dismiss` puts it away;
//!   `do <index> <item>`: what an item of it does, as `do 3 Play Next`
//! - `settings <section>`: open Settings (as ⌘, does) on that section, `library`,
//!   `lookups`, `appearance`, `lastfm` or `about`; `settings shot <path>`: a picture of it;
//!   `settings letters on|off`, `settings watching on|off`: as its switches do;
//!   `settings add <path>`: add that music folder, as the folder chooser does;
//!   `settings zone`: open the form for a zone; `settings choose <n>`: choose the
//!   nth zone of the list; `settings focus`: make it the key window, as a
//!   click on it would; `settings close`: as ⌘W does
//! - `devices choose <name>`: open that device's page, as its tab in the column does;
//!   `devices show changes|rules|history|music`: that part of it, as its tile does;
//!   `devices by album|artist|track|rule`: group the list shown so, as its pop-up does;
//!   `devices drive open|tracks|edition|verified|rip|stop|keep|eject`: the first CD
//!   drive's page, a part of it or a button of it;
//!   `devices icons`: open the card of drawings, or close it, as Icon… in its dots does
//! - `lean`: open Lean back, or close it, as the player bar's button does
//! - `connection`: hold the pointer on the title bar's connection, as hovering it does;
//!   `connection leave` lets go
//! - `upnext`: open or close Up next's card, as ⌥⌘U does; `upnext open` or `upnext close`
//! - `press <x> <y>`, `move <x> <y>`, `release`: the left button held down
//!   there, the pointer moved there in steps while it is held, and let go
//!   where it is, as a drag by hand; in points from the window's top left
//! - `mem <label>`: print the memory footprint
//! - `count <label>`: print how many frames were drawn and covers asked of
//!   the server since the last count
//! - `held <label>`: print whether a drag that has ended still holds a
//!   picture, and how many pictures wait to leave the sprite atlas
//! - `waits <label>`: print how long tiles waited for their pictures since
//!   the last, with `RITORNEL_GPUI_WAITS=1` (`waits.rs`); `waits -` starts
//!   the count again
//! - `launch hold <scene>` / `launch clear`: hold a launch, loading, update, or
//!   satellite state for capture
//! - `close`: close the window, as its close button does; the app runs on
//! - `quit`

#![allow(
    clippy::print_stderr,
    reason = "a developer's tool: it reports on standard error"
)]

use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AnyWindowHandle, AsyncApp, TouchPhase, px, size};
use ritornel_contract::methods::{AlbumsList, ArtistsList};
use ritornel_contract::{AlbumTile, ArtistRow, ListParams};

use crate::shell::{MainWindow, Shell};

fn shell_of(root: gpui::AnyView, cx: &gpui::App) -> Option<gpui::Entity<Shell>> {
    root.downcast::<MainWindow>()
        .ok()
        .map(|window| window.read(cx).shell.clone())
}

/// Returns the current main window, falling back to any reopened `MainWindow`
/// after a `close` step.
fn live_main(current: AnyWindowHandle, cx: &mut AsyncApp) -> AnyWindowHandle {
    cx.update(|cx| {
        cx.windows()
            .into_iter()
            .find(|window| window.downcast::<MainWindow>().is_some())
            .unwrap_or(current)
    })
}

thread_local! {
    /// Frames drawn so far, for `count`.
    static FRAMES: Cell<u64> = const { Cell::new(0) };
}

/// A frame is drawn.
pub(crate) fn frame() {
    FRAMES.with(|frames| frames.set(frames.get() + 1));
}

pub(crate) fn run(
    script: String,
    mut window: AnyWindowHandle,
    cx: &mut AsyncApp,
) -> gpui::Task<()> {
    cx.spawn(async move |cx| {
        // Where the pointer is, for a drag by hand.
        let mut pointer = gpui::point(px(0.), px(0.));
        // Frames, covers asked for, and when, at the last count.
        let mut counted = (
            FRAMES.with(Cell::get),
            crate::net::art_reads(),
            Instant::now(),
        );
        for step in script
            .split(';')
            .map(str::trim)
            .filter(|step| !step.is_empty())
        {
            window = live_main(window, cx);
            let (verb, rest) = step.split_once(' ').unwrap_or((step, ""));
            match verb {
                "wait" => {
                    let ms = rest.trim().parse().unwrap_or(500);
                    cx.background_executor()
                        .timer(Duration::from_millis(ms))
                        .await;
                }
                "shot" => {
                    // Run on a display no one sees (`RITORNEL_TEST_DISPLAY`), the
                    // window is never covered, and so never stale.
                    let path = std::path::PathBuf::from(rest.trim());
                    crate::platform::screenshot(window, &path, cx);
                }
                "pull" | "lift" => {
                    // A touchpad's pull of the wall, held, or the fingers lifting.
                    let by: f32 = rest.trim().parse().unwrap_or(0.);
                    let lifting = verb == "lift";
                    let _ = window.update(cx, |root, window, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            let viewport = crate::wall::viewport_of(window).1;
                            shell.read(cx).wall.clone().update(cx, |wall, cx| {
                                use crate::elastic::{ScrollPhase, Wheel};
                                let now = std::time::Instant::now();
                                if lifting {
                                    let wheel = Wheel::touch(0., ScrollPhase::Ended);
                                    wall.scroll_by(wheel, TouchPhase::Ended, viewport, now);
                                } else {
                                    let wheel = Wheel::touch(0., ScrollPhase::Began);
                                    wall.scroll_by(wheel, TouchPhase::Started, viewport, now);
                                    for _ in 0..10 {
                                        let wheel = Wheel::touch(by / 10., ScrollPhase::Changed);
                                        wall.scroll_by(wheel, TouchPhase::Moved, viewport, now);
                                    }
                                }
                                cx.notify();
                            });
                        }
                    });
                }
                "jump" => {
                    let by: f32 = rest.trim().parse().unwrap_or(0.);
                    let _ = window.update(cx, |root, window, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            shell.update(cx, |shell, cx| {
                                let viewport = crate::wall::viewport_of(window).1;
                                let scroll = if let Some(p) = shell.album_page() {
                                    Some(p.read(cx).scroll.clone())
                                } else if let Some(p) = shell.history_page() {
                                    Some(p.read(cx).scroll.clone())
                                } else {
                                    shell.artist_page().map(|p| p.read(cx).scroll.clone())
                                };
                                if let Some(scroll) = scroll {
                                    scroll.update(cx, |s, cx| s.jump(by, viewport, cx));
                                    return;
                                }
                                shell.wall.update(cx, |wall, cx| {
                                    wall.scroll_by(
                                        crate::elastic::Wheel::plain(by),
                                        TouchPhase::Started,
                                        viewport,
                                        std::time::Instant::now(),
                                    );
                                    cx.notify();
                                });
                            });
                        }
                    });
                }
                "point" | "hold" => {
                    let numbers: Vec<f32> = rest
                        .split_whitespace()
                        .filter_map(|word| word.parse().ok())
                        .collect();
                    let _ = window.update(cx, |root, window, cx| {
                        let size = window.viewport_size();
                        if let Some(shell) = shell_of(root, cx)
                            && let Some(history) = shell.read(cx).history_page()
                        {
                            history.update(cx, |history, cx| {
                                match (verb, numbers.as_slice()) {
                                    ("point", [across, down]) => history.point(
                                        gpui::point(size.width * *across, size.height * *down),
                                        cx,
                                    ),
                                    ("hold", [n]) => history.hold(*n as usize, cx),
                                    _ => {}
                                }
                                cx.notify();
                            });
                        }
                    });
                }
                "open" => {
                    let index: usize = rest.trim().parse().unwrap_or(0);
                    let _ = window.update(cx, |root, window, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            shell.update(cx, |shell, cx| shell.open_index(index, window, cx));
                        }
                    });
                }
                "type" => {
                    // Characters, each a key, as typed on the window.
                    for character in rest.chars() {
                        let key = if character == ' ' {
                            "space".to_owned()
                        } else {
                            character.to_string()
                        };
                        let keystroke = gpui::Keystroke {
                            modifiers: gpui::Modifiers::default(),
                            key,
                            key_char: Some(character.to_string()),
                        };
                        let _ = window
                            .update(cx, |_, window, cx| window.dispatch_keystroke(keystroke, cx));
                        cx.background_executor()
                            .timer(Duration::from_millis(80))
                            .await;
                    }
                }
                "key" => {
                    // One key by name, as GPUI writes it: `down`, `enter`, `cmd-down`, `escape`.
                    let name: &'static str = Box::leak(rest.trim().to_owned().into_boxed_str());
                    if let Ok(keystroke) = gpui::Keystroke::parse(name) {
                        let _ = window
                            .update(cx, |_, window, cx| window.dispatch_keystroke(keystroke, cx));
                    }
                }
                "display" => {
                    let _ = window.update(cx, |root, _, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            let wall = shell.read(cx).wall.clone();
                            wall.update(cx, |wall, cx| {
                                let styles = wall.kind.styles();
                                let label = rest.trim();
                                if let Some(style) = styles
                                    .iter()
                                    .find(|s| s.label().eq_ignore_ascii_case(label))
                                {
                                    cx.emit(crate::wall::Choice::Display(*style));
                                }
                            });
                        }
                    });
                }
                "wall" => {
                    // `wall artists` or `wall albums year`: as the controls choose.
                    let mut words = rest.split_whitespace();
                    let kind = match words.next() {
                        Some("albums") => crate::wall::WallKind::Albums,
                        Some("songs") => crate::wall::WallKind::Songs,
                        _ => crate::wall::WallKind::Artists,
                    };
                    let order = words.next().and_then(crate::wall::order_named);
                    let _ = window.update(cx, |root, _, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            let wall = shell.read(cx).wall.clone();
                            wall.update(cx, |_, cx| {
                                cx.emit(crate::wall::Choice::Collection(kind));
                                if let Some(order) = order {
                                    cx.emit(crate::wall::Choice::Order(order));
                                }
                            });
                        }
                    });
                }
                "tab" => {
                    let wanted = rest.trim().to_lowercase();
                    let tab = crate::stage::Tab::ALL
                        .into_iter()
                        .find(|tab| tab.label().to_lowercase() == wanted);
                    let _ = window.update(cx, |root, _, cx| {
                        if let (Some(shell), Some(tab)) = (shell_of(root, cx), tab) {
                            shell.update(cx, |shell, cx| shell.go(tab, cx));
                        }
                    });
                }
                "album" => {
                    let words: Vec<&str> = rest.split_whitespace().collect();
                    let _ = window.update(cx, |root, _, cx| {
                        let Some(shell) = shell_of(root, cx) else {
                            return;
                        };
                        let Some(album) = shell.read(cx).album_page() else {
                            return;
                        };
                        let number = |at: usize| {
                            words
                                .get(at)
                                .and_then(|word| word.parse::<usize>().ok())
                                .unwrap_or(0)
                        };
                        album.update(cx, |album, cx| match words.first().copied() {
                            Some("play") => album.play_all(crate::player::Doing::Play, cx),
                            Some("shuffle") => album.play_all(crate::player::Doing::Shuffle, cx),
                            Some("row") => album.play_from(number(1), cx),
                            Some("next") => album.play_next(number(1), cx),
                            Some("rate") => album.rate(number(1), number(2) as u32, cx),
                            _ => {}
                        });
                    });
                }
                "artist" => open_named(window, cx, Target::Artist, rest).await,
                "goto" => open_named(window, cx, Target::Album, rest).await,
                "record" => {
                    // A click on the nth record of the page open.
                    let n: usize = rest.trim().parse().unwrap_or(0);
                    let _ = window.update(cx, |root, _, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            let (album, artist) = {
                                let shell = shell.read(cx);
                                (shell.album_page(), shell.artist_page())
                            };
                            if let Some(album) = album {
                                album.update(cx, |album, cx| album.open_record(n, cx));
                            } else if let Some(artist) = artist {
                                artist.update(cx, |artist, cx| artist.open_record(n, cx));
                            }
                        }
                    });
                }
                "up" => {
                    // The banner's way back, on the page open.
                    let _ = window.update(cx, |root, _, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            let (album, artist) = {
                                let shell = shell.read(cx);
                                (shell.album_page(), shell.artist_page())
                            };
                            if let Some(album) = album {
                                album.update(cx, |album, cx| album.up_to_artist(cx));
                            } else if let Some(artist) = artist {
                                artist.update(cx, |artist, cx| artist.up(cx));
                            }
                        }
                    });
                }
                "devices" => {
                    let words: Vec<&str> = rest.split_whitespace().collect();
                    let _ = window.update(cx, |root, _, cx| {
                        let Some(shell) = shell_of(root, cx) else {
                            return;
                        };
                        if let Some(devices) = shell.read(cx).devices_page() {
                            devices.update(cx, |devices, cx| devices.scripted(&words, cx));
                        }
                    });
                }
                "lean" => {
                    let _ = window.update(cx, |root, window, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            shell.update(cx, |shell, cx| shell.toggle_lean(window, cx));
                        }
                    });
                }
                "history" => {
                    let cmd = rest.trim().to_owned();
                    let _ = window.update(cx, |root, window, cx| {
                        if let Some(shell) = shell_of(root, cx)
                            && let Some(history) = shell.read(cx).history_page()
                        {
                            history.update(cx, |history, cx| history.scripted(&cmd, window, cx));
                        }
                    });
                }
                "back" => {
                    let _ = window.update(cx, |root, window, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            shell.update(cx, |shell, cx| shell.back(window, cx));
                        }
                    });
                }
                "forward" => {
                    let _ = window.update(cx, |root, window, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            shell.update(cx, |shell, cx| shell.forward(window, cx));
                        }
                    });
                }
                "size" => {
                    if let Some((w, h)) = rest.trim().split_once('x')
                        && let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>())
                    {
                        let _ = window.update(cx, |_, window, _| window.resize(size(px(w), px(h))));
                    }
                }
                "do" => {
                    // `do <index> <item>`: what that tile's menu item does.
                    let (index, item) = rest.trim().split_once(' ').unwrap_or((rest, ""));
                    let index: usize = index.parse().unwrap_or(0);
                    let item = item.to_owned();
                    let _ = window.update(cx, |root, _, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            let wall = shell.read(cx).wall.clone();
                            wall.update(cx, |wall, cx| {
                                if let Some(row) = wall.row(index) {
                                    crate::menu::act(wall, &row, &item, cx);
                                }
                            });
                        }
                    });
                }
                "menu" => {
                    let index: usize = rest.trim().parse().unwrap_or(0);
                    let _ = window.update(cx, |root, window, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            let wall = shell.read(cx).wall.clone();
                            wall.update(cx, |wall, cx| {
                                if let (Some(row), Some(art)) =
                                    (wall.row(index), wall.art_bounds(index))
                                {
                                    let at =
                                        gpui::point(art.origin.x + px(60.), art.origin.y + px(60.));
                                    crate::menu::record_menu(wall, row, at, window, cx);
                                }
                            });
                        }
                    });
                }
                "dismiss" => {
                    cx.update(crate::platform::dismiss_menu);
                }
                "rclick" | "click" => {
                    // `rclick <x> <y>`: a right-click there, in points from
                    // the window's top left; `click` a left one.
                    let mut words = rest.split_whitespace().map(str::parse::<f32>);
                    if let (Some(Ok(x)), Some(Ok(y))) = (words.next(), words.next()) {
                        let button = if verb == "rclick" {
                            gpui::MouseButton::Right
                        } else {
                            gpui::MouseButton::Left
                        };
                        let position = gpui::point(px(x), px(y));
                        // The pointer goes there first: what is under it is
                        // found as it moves.
                        let _ = window.update(cx, |_, window, cx| {
                            window.dispatch_event(
                                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                    position,
                                    pressed_button: None,
                                    modifiers: gpui::Modifiers::default(),
                                }),
                                cx,
                            );
                        });
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                        let _ = window.update(cx, |_, window, cx| {
                            window.dispatch_event(
                                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                    button,
                                    position,
                                    modifiers: gpui::Modifiers::default(),
                                    click_count: 1,
                                    first_mouse: false,
                                }),
                                cx,
                            );
                            window.dispatch_event(
                                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                                    button,
                                    position,
                                    modifiers: gpui::Modifiers::default(),
                                    click_count: 1,
                                }),
                                cx,
                            );
                        });
                    }
                }
                "connection" => {
                    let over = rest.trim() != "leave";
                    let _ = window.update(cx, |root, _, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            shell.update(cx, |shell, cx| shell.hover_connection(over, cx));
                        }
                    });
                }
                "upnext" => {
                    let open = match rest.trim() {
                        "open" => Some(true),
                        "close" => Some(false),
                        _ => None,
                    };
                    let _ = window.update(cx, |root, _, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            shell.update(cx, |shell, cx| shell.toggle_card(open, cx));
                        }
                    });
                }
                "press" | "move" | "release" => {
                    let mut words = rest.split_whitespace().map(str::parse::<f32>);
                    let to = match (words.next(), words.next()) {
                        (Some(Ok(x)), Some(Ok(y))) => gpui::point(px(x), px(y)),
                        _ => pointer,
                    };
                    let left = gpui::MouseButton::Left;
                    let steps = if verb == "move" { 12 } else { 1 };
                    let from = pointer;
                    for step in 1..=steps {
                        let t = step as f32 / steps as f32;
                        let position = from + (to - from) * t;
                        let input = match verb {
                            "press" => gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                button: left,
                                position,
                                modifiers: gpui::Modifiers::default(),
                                click_count: 1,
                                first_mouse: false,
                            }),
                            "move" => gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                position,
                                pressed_button: Some(left),
                                modifiers: gpui::Modifiers::default(),
                            }),
                            _ => gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                                button: left,
                                position,
                                modifiers: gpui::Modifiers::default(),
                                click_count: 1,
                            }),
                        };
                        if verb == "press" {
                            // The pointer comes there first, as a hand's would.
                            let _ = window.update(cx, |_, window, cx| {
                                window.dispatch_event(
                                    gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                        position,
                                        pressed_button: None,
                                        modifiers: gpui::Modifiers::default(),
                                    }),
                                    cx,
                                );
                            });
                        }
                        let _ = window.update(cx, |_, window, cx| {
                            window.dispatch_event(input, cx);
                        });
                        cx.background_executor()
                            .timer(Duration::from_millis(16))
                            .await;
                    }
                    pointer = to;
                }
                "launch" => {
                    let arg = rest.trim();
                    let hold = if let Some(spec) = arg.strip_prefix("hold ") {
                        let parsed = crate::launch::Hold::parse(spec.trim());
                        if parsed.is_none() {
                            eprintln!("script: unknown launch state {spec}");
                        }
                        parsed
                    } else {
                        None
                    };
                    let _ = window.update(cx, |root, _, cx| {
                        if let Some(shell) = shell_of(root, cx) {
                            shell.update(cx, |shell, cx| shell.hold_launch(hold, cx));
                        }
                    });
                }
                "settings" => settings(rest, cx),
                "close" => {
                    let _ = window.update(cx, |_, window, _| window.remove_window());
                }
                "count" => {
                    let now = (
                        FRAMES.with(Cell::get),
                        crate::net::art_reads(),
                        Instant::now(),
                    );
                    let secs = now.2.duration_since(counted.2).as_secs_f64();
                    let frames = now.0 - counted.0;
                    eprintln!(
                        "count {}: {frames} frames in {secs:.1} s, {:.1} a second; {} \
                            covers asked for",
                        rest.trim(),
                        frames as f64 / secs.max(1e-3),
                        now.1 - counted.1
                    );
                    counted = now;
                }
                "held" => {
                    let carried = cx.update(|cx| crate::carry::holds_picture(cx));
                    eprintln!(
                        "held {}: a picture carried {}, {} waiting to leave the atlas",
                        rest.trim(),
                        if carried { "still held" } else { "let go" },
                        crate::covers::waiting_drops()
                    );
                }
                "mem" => eprintln!("mem {}: {}", rest.trim(), crate::platform::memory_line()),
                "waits" => crate::waits::report(rest.trim()),
                "quit" => {
                    cx.update(|cx| cx.quit());
                }
                _ => eprintln!("script: unknown step {step}"),
            }
        }
    })
}

#[derive(Clone, Copy)]
enum Target {
    Artist,
    Album,
}

/// Looks up an artist or album by exact name via stateless `{artists,albums}.list`
/// (up to 50 matches) and opens its page in `window`, or logs a miss to stderr.
/// Does nothing when no server session is attached.
async fn open_named(window: AnyWindowHandle, cx: &mut AsyncApp, target: Target, rest: &str) {
    let wanted = rest.trim();
    let net = window
        .update(cx, |root, _, cx| {
            shell_of(root, cx).and_then(|shell| shell.read(cx).net(cx))
        })
        .ok()
        .flatten();
    let Some(net) = net else { return };
    let client = Arc::clone(&net.client);
    let text = wanted.to_owned();
    enum Found {
        Artist(ArtistRow),
        Album(AlbumTile),
    }

    let found = net
        .rt()
        .spawn(async move {
            let params = ListParams {
                text: Some(text.clone()),
                filter: None,
                sort: None,
                offset: 0,
                limit: Some(50),
                include_sections: None,
                as_of_at_ms: None,
            };
            match target {
                Target::Artist => client
                    .call::<ArtistsList>(&params)
                    .await
                    .ok()?
                    .items
                    .into_iter()
                    .find(|artist| artist.name.as_deref() == Some(text.as_str()))
                    .map(Found::Artist),
                Target::Album => client
                    .call::<AlbumsList>(&params)
                    .await
                    .ok()?
                    .items
                    .into_iter()
                    .find(|tile| tile.title.as_deref() == Some(text.as_str()))
                    .map(Found::Album),
            }
        })
        .await
        .ok()
        .flatten();
    if let Some(row) = found {
        let _ = window.update(cx, |root, window, cx| {
            if let Some(shell) = shell_of(root, cx) {
                shell.update(cx, |shell, cx| match row {
                    Found::Artist(artist) => {
                        shell.open_artist(
                            artist.artist_id.into(),
                            wanted.to_owned().into(),
                            window,
                            cx,
                        );
                    }
                    Found::Album(tile) => {
                        let row = Arc::new(crate::wall::TileRow::of_album(tile));
                        shell.open_album(row, None, None, window, cx);
                    }
                });
            }
        });
    } else {
        match target {
            Target::Artist => eprintln!("artist: no artist named {wanted}"),
            Target::Album => eprintln!("goto: no record titled {wanted}"),
        }
    }
}

/// A step of the Settings window's.
fn settings(rest: &str, cx: &mut AsyncApp) {
    use crate::settings::{self, Section};
    let words: Vec<&str> = rest.split_whitespace().collect();
    let on = words.get(1) == Some(&"on");
    let open = cx.update(|cx| settings::window(cx));
    let model = open.and_then(|open| {
        open.update(cx, |settings, _, _| settings.model().clone())
            .ok()
    });
    match words.first().copied() {
        Some("shot") => {
            let path = std::path::PathBuf::from(words.get(1).copied().unwrap_or("settings.png"));
            if let Some(open) = open {
                crate::platform::screenshot(open.into(), &path, cx);
            }
        }
        Some("focus") => {
            if let Some(open) = open {
                let _ = open.update(cx, |_, window, _| window.activate_window());
            }
        }
        Some("close") => {
            if let Some(open) = open {
                let _ = open.update(cx, |_, window, _| window.remove_window());
            }
        }
        Some("letters") => cx.update(|cx| crate::remember::set_letters(on, cx)),
        Some("add") => {
            let path = rest.trim_start()["add".len()..].trim().to_owned();
            if let Some(model) = model {
                model.update(cx, |model, cx| model.add_folder(path, cx).detach());
            }
        }
        Some("watching") => {
            if let Some(model) = model {
                model.update(cx, |model, cx| model.set_watching(on, cx));
            }
        }
        Some("zone") => {
            if let Some(open) = open {
                let _ = open.update(cx, |settings, _, cx| settings.start_adding(cx));
            }
        }
        Some("choose") => {
            let index = words.get(1).and_then(|word| word.parse().ok());
            if let Some(model) = model {
                model.update(cx, |model, cx| {
                    model.chosen = index;
                    cx.notify();
                });
            }
        }
        Some(name) => {
            let Some(section) = Section::named(name) else {
                eprintln!("script: no section of Settings named {name}");
                return;
            };
            cx.update(|cx| settings::open(Some(section), cx));
        }
        None => cx.update(|cx| settings::open(None, cx)),
    }
}

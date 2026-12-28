//! The GPUI desktop client for Ritornel. See docs/internals/desktop.md.

// A release build on Windows is a windowed program, so starting it from the
// Start menu opens no console beside it, as a Mac app opens no terminal. A
// debug build keeps its console for the developer lines; a release build
// prints them only where its output is redirected.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod album;
mod artist;
mod artwork;
mod away;
mod banner;
mod bar;
mod blank;
mod blur;
mod carry;
mod covers;
mod devices;
mod dock;
mod drawn;
mod elastic;
mod find;
mod frame;
mod frost;
mod history;
mod icons;
mod input;
mod launch;
mod layout;
mod lean;
mod library_header;
mod link;
mod logs;
mod measure;
mod menu;
mod motion;
mod moves;
mod net;
mod notices;
mod places;
mod platform;
mod player;
mod problem;
mod record;
mod remember;
mod sandbox;
#[cfg(feature = "dev-tools")]
mod script;
mod search;
mod separate;
#[cfg(test)]
mod server_tests;
mod settings;
mod shell;
mod speaker;
mod stage;
mod swipe;
mod theme;
mod tracks;
mod upnext;
mod waits;
mod wall;
mod words;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    App, AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, point, px, size,
};
use ritornel_ui::{accent, button, controls, marks, tracked};

use crate::measure::Fling;
use crate::shell::{AppState, MainWindow};
use crate::wall::Wall;

struct Args {
    /// `None`: use `RITORNEL_DATA_DIR` or the system default data directory.
    data_dir: Option<PathBuf>,
    width: f32,
    height: f32,
    /// Run the measure's fling for this many seconds, then quit.
    measure: Option<f32>,
    out: Option<PathBuf>,
    seed: u64,
    label: String,
    script: Option<String>,
    /// What the sandbox the app runs on is called (`sandbox.rs`).
    sandbox: Option<String>,
    #[cfg(feature = "dev-tools")]
    open_device: Option<String>,
}

fn args() -> Result<Args, String> {
    parse_args(std::env::args().skip(1))
}

fn parse_args(list: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        data_dir: None,
        width: 1400.,
        height: 900.,
        measure: None,
        out: None,
        seed: 7,
        label: String::new(),
        script: None,
        sandbox: None,
        #[cfg(feature = "dev-tools")]
        open_device: None,
    };
    let mut list = list.into_iter();
    while let Some(arg) = list.next() {
        let mut value = || list.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--data-dir" => args.data_dir = Some(PathBuf::from(value()?)),
            "--size" => {
                let text = value()?;
                let (w, h) = text.split_once('x').ok_or("--size is WIDTHxHEIGHT")?;
                args.width = w.parse().map_err(|_| "--size is WIDTHxHEIGHT")?;
                args.height = h.parse().map_err(|_| "--size is WIDTHxHEIGHT")?;
            }
            "--measure" => {
                args.measure = Some(value()?.parse().map_err(|_| "--measure takes seconds")?)
            }
            "--out" => args.out = Some(PathBuf::from(value()?)),
            "--seed" => args.seed = value()?.parse().map_err(|_| "--seed takes a number")?,
            "--label" => args.label = value()?,
            "--script" if cfg!(feature = "dev-tools") => args.script = Some(value()?),
            "--script" => {
                return Err("--script requires building with `--features dev-tools`".to_owned());
            }
            #[cfg(feature = "dev-tools")]
            "--open-device" => args.open_device = Some(value()?),
            #[cfg(feature = "dev-tools")]
            "--sandbox" => match value()? {
                label if label.trim().is_empty() => return Err("--sandbox needs a name".to_owned()),
                label => args.sandbox = Some(label),
            },
            other => return Err(format!("unknown argument {other}")),
        }
    }
    // `scripts/check-shipped-server.py` looks for these words in a shipped app.
    #[cfg(feature = "dev-tools")]
    if args.sandbox.is_some() && args.data_dir.is_none() {
        return Err("--sandbox needs --data-dir, so it never opens your own library".to_owned());
    }
    #[cfg(feature = "dev-tools")]
    if args.open_device.is_some() && args.sandbox.is_none() {
        return Err("--open-device requires --sandbox".to_owned());
    }
    Ok(args)
}

/// A line on standard error for a developer, when `RITORNEL_GPUI_DEBUG` is set.
#[allow(clippy::print_stderr)]
pub(crate) fn debug(line: std::fmt::Arguments<'_>) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("RITORNEL_GPUI_DEBUG").is_some()) {
        eprintln!("{line}");
    }
}

/// What the program says when it cannot start, on standard error.
#[allow(clippy::print_stderr)]
fn complain(line: std::fmt::Arguments<'_>) {
    eprintln!("ritornel-gpui: {line}");
}

fn main() {
    let args = match args() {
        Ok(args) => args,
        Err(problem) => {
            complain(format_args!("{problem}"));
            std::process::exit(2);
        }
    };
    logs::init(args.data_dir.as_deref());
    // What the Dock's icon does when the app is running, set once the app
    // has started (GPUI takes the handler before then).
    type Reopen = Box<dyn FnMut(&mut App)>;
    let reopen: Rc<RefCell<Option<Reopen>>> = Rc::default();
    let on_reopen = reopen.clone();
    // GPUI starts its sprite clock inside with_platform. Sample the time after
    // platform setup so that resuming the bars preserves their held phase.
    let platform = gpui_platform::current_platform(false);
    let scene_clock = marks::SceneClock(std::time::Instant::now());
    let app = gpui::Application::with_platform(platform).with_assets(icons::Icons);
    app.on_reopen(move |cx| {
        if let Some(reopen) = on_reopen.borrow_mut().as_mut() {
            reopen(cx);
        }
    });
    app.run(move |cx: &mut App| {
        cx.set_global(scene_clock);
        if let Err(error) = cx.text_system().add_fonts(vec![
            std::borrow::Cow::Borrowed(include_bytes!("../fonts/InterTight-Medium.ttf")),
            std::borrow::Cow::Borrowed(include_bytes!("../fonts/InterTight-SemiBold.ttf")),
        ]) {
            complain(format_args!("could not load Library fonts: {error}"));
        }
        frame::menus(cx);
        input::bind_keys(cx);
        // Whatever the system needs set up: on a Mac, reading what a
        // touchpad's scroll says that GPUI does not pass on; on Linux,
        // following the desktop portal's reduced-motion preference.
        platform::start(cx);
        marks::follow_motion(platform::reduce_motion);
        // The accent follows the system's: its first reading before the
        // first frame where the system gives one at once (and an accent
        // held for testing even where it gives none), and each change as it
        // comes, every window drawn again for it.
        let mut accents = platform::accents(cx);
        theme::follow_accent(accents.now().flatten());
        cx.spawn(async move |cx| {
            while let Some(accent) = accents.next().await {
                if theme::follow_accent(accent) {
                    cx.update(|cx| cx.refresh_windows());
                }
            }
        })
        .detach();
        // Before the link, which starts no server on a sandbox.
        if let Some(label) = &args.sandbox {
            cx.set_global(sandbox::Sandbox::new(label));
            #[cfg(feature = "dev-tools")]
            if let Some(name) = args.open_device {
                cx.set_global(sandbox::StartDevice(name));
            }
        }
        let link = link::new(args.data_dir.as_deref(), cx);
        let state = AppState::new(link.clone(), cx);
        cx.set_global(menu::AppPlayer(state.player.clone()));
        // How the app looks, as remembered, for every window to follow.
        cx.set_global(remember::Looks::remembered());
        let scripted = args.script.is_some();
        settings::install(link.clone(), scripted, cx);
        let stop = link.read(cx).stop_started();
        let quitting = link.read(cx).quitting.clone();
        let native = cx.to_async();
        platform::defer_native_quit(&stop, quitting.clone(), move || {
            native.spawn(async |cx| cx.update(close_windows)).detach();
        });
        dock::install(state.player.clone(), cx);
        install_quit(stop, quitting, cx);
        // A test that must not be seen opens on the display it names
        // (`scripts/desktop.sh` resolves one when `RITORNEL_OFFSCREEN=1`),
        // out of the Dock (developer-only).
        #[cfg(not(any(test, feature = "dev-tools")))]
        let display = None;
        #[cfg(any(test, feature = "dev-tools"))]
        let display = match std::env::var("RITORNEL_TEST_DISPLAY") {
            Err(_) => None,
            Ok(wanted) => {
                let displays = cx.displays();
                // By the system's number for it (on a Mac, its
                // `CGDirectDisplayID`), which GPUI keeps as its ID.
                let found = displays
                    .iter()
                    .find(|display| u64::from(display.id()).to_string() == wanted.trim());
                // Never on the screen in front instead: a test that cannot
                // be hidden does not run.
                let Some(found) = found else {
                    let seen: Vec<String> = displays
                        .iter()
                        .map(|display| u64::from(display.id()).to_string())
                        .collect();
                    complain(format_args!(
                        "no display at {wanted}; there are {}",
                        seen.join(", ")
                    ));
                    cx.quit();
                    return;
                };
                platform::keep_out_of_the_dock();
                Some(found.id())
            }
        };
        #[cfg(any(test, feature = "dev-tools"))]
        cx.set_global(TestDisplay(display));
        let first = Opening {
            prepared: None,
            display,
            width: args.width,
            height: args.height,
            measure: args.measure.map(|seconds| Measure {
                seconds,
                out: args.out.clone(),
                seed: args.seed,
                label: args.label.clone(),
                stay: scripted,
            }),
        };
        // On a Mac, closing the window leaves the app running, and the
        // Dock's icon brings a window back: a new one restoring the kept
        // navigation state when it was closed, the one there is otherwise
        // (a measure never opens a second).
        let presenting = Rc::new(Cell::new(true));
        let reopen_presenting = presenting.clone();
        let reopen_state = state.clone();
        *reopen.borrow_mut() = Some(Box::new(move |cx| {
            let again = Opening {
                prepared: None,
                display,
                width: args.width,
                height: args.height,
                measure: None,
            };
            reopen_main(again, &reopen_state, &reopen_presenting, scripted, cx);
        }));
        present_wall(
            first,
            state,
            PresentKind::Initial {
                script: args.script,
            },
            presenting,
            cx,
        );
    });
}

/// Brings back the main window when the Dock asks to reopen the app: activates
/// an existing main window, or opens a new one restoring parked navigation
/// state. When reopening lands on a Library page, pre-loads the parked visit
/// for up to `launch::PRESENT_WAIT` so the first frame draws the Library
/// instead of flashing a loading state. Does nothing once Quit has begun or
/// while another main window is already waiting to present.
fn reopen_main(
    opening: Opening,
    state: &AppState,
    presenting: &Rc<Cell<bool>>,
    quiet: bool,
    cx: &mut App,
) {
    if state.link.read(cx).quitting.get() || presenting.get() {
        return;
    }
    let shown = cx
        .windows()
        .into_iter()
        .find(|window| window.downcast::<MainWindow>().is_some());
    match shown {
        Some(window) => start_or_activate(None, quiet, window, cx),
        None => match state.nav.read(cx).reopen_target(cx) {
            shell::ReopenTarget::Library(visit) => {
                presenting.set(true);
                present_wall(
                    opening,
                    state.clone(),
                    PresentKind::Reopen { visit, quiet },
                    presenting.clone(),
                    cx,
                );
            }
            shell::ReopenTarget::Other => match open_main(opening, state.clone(), cx) {
                Ok(window) => start_or_activate(None, quiet, window.into(), cx),
                Err(_) => complain(format_args!("the window could not be opened again")),
            },
        },
    }
}

/// Keep the event loop running until the server exits. GPUI's quit observers
/// have only 200 ms once native termination has begun.
fn install_quit(stop: link::ServerStop, quitting: Rc<Cell<bool>>, cx: &mut App) {
    let requested = quitting.clone();
    let on_action = stop.clone();
    cx.on_action(move |_: &frame::Quit, cx| {
        if requested.replace(true) {
            return;
        }
        close_windows(cx);
        let stop = on_action.clone();
        cx.spawn(async move |cx| {
            stop.await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    cx.on_app_quit(move |_| {
        // An OS shutdown can overtake explicit Quit. Its final callback must
        // finish any requested stop before the platform terminates the process.
        if stop.peek().is_none() && (quitting.get() || !platform::SERVER_APART) {
            futures::executor::block_on(stop.clone());
        }
        logs::lifecycle("desktop stopped");
        async {}
    })
    .detach();
}

/// Closes every window at Quit, for good: a hidden one would come back with
/// the Dock's icon while the server stops. The app stays until `cx.quit()`.
fn close_windows(cx: &mut App) {
    cx.set_quit_mode(gpui::QuitMode::Explicit);
    // The window dispatching Quit is still borrowed until the action returns.
    cx.defer(|cx| {
        for window in cx.windows() {
            let _ = window.update(cx, |_, window, _| window.remove_window());
        }
    });
}

/// Starts a `--script` run, brings a quiet window forward without stealing
/// focus, or activates the window and app normally.
fn start_or_activate(
    script: Option<String>,
    quiet: bool,
    window: gpui::AnyWindowHandle,
    cx: &mut App,
) {
    #[cfg(feature = "dev-tools")]
    if let Some(script) = script {
        let _ = window.update(cx, |_, window, _| platform::bring_forward_quietly(window));
        script::run(script, window, &mut cx.to_async()).detach();
        return;
    }
    let _ = script;
    if quiet {
        let _ = window.update(cx, |_, window, _| platform::bring_forward_quietly(window));
    } else {
        let _ = window.update(cx, |_, window, _| window.activate_window());
        cx.activate(true);
    }
}

/// The display no one sees that a test runs on (`RITORNEL_TEST_DISPLAY`),
/// where every window of the app opens, or `None` outside a test.
#[cfg(any(test, feature = "dev-tools"))]
pub(crate) struct TestDisplay(pub Option<gpui::DisplayId>);

#[cfg(any(test, feature = "dev-tools"))]
impl gpui::Global for TestDisplay {}

/// A window's options without GPUI's default 30 fps limits for a window
/// without focus and for Low Power Mode, so its motion can run at the
/// display's rate: a visible window moves the same either way. GPUI's limit
/// under serious thermal pressure stays.
pub(crate) fn full_rate() -> WindowOptions {
    WindowOptions {
        inactive_frame_interval: None,
        low_power_frame_interval: None,
        ..Default::default()
    }
}

enum PresentKind {
    Initial {
        script: Option<String>,
    },
    Reopen {
        visit: Option<Rc<wall::Visit>>,
        quiet: bool,
    },
}

/// Starts the first Library list before presenting the main window, waiting up
/// to `launch::PRESENT_WAIT` (250 ms) so a fast start or warm reopen draws the
/// Library on its first frame without flashing a loading state. Never waits for
/// artwork.
fn present_wall(
    mut opening: Opening,
    state: AppState,
    kind: PresentKind,
    presenting: Rc<Cell<bool>>,
    cx: &mut App,
) {
    let visit = match &kind {
        PresentKind::Initial { .. } => None,
        PresentKind::Reopen { visit, .. } => visit.clone(),
    };
    let preloaded_visit = visit.is_some();
    let wall = cx.new(|cx| {
        Wall::new_with_visit(
            state.link.clone(),
            state.player.clone(),
            visit.as_deref(),
            cx,
        )
    });
    let start = std::time::Instant::now();
    let step = std::time::Duration::from_millis(8);
    cx.spawn(async move |cx| {
        let mut waited = std::time::Duration::ZERO;
        while start.elapsed().max(waited) < launch::PRESENT_WAIT
            && !cx.update(|cx| {
                (preloaded_visit && !state.nav.read(cx).has_saved())
                    || ready_to_present(&wall, &state.link, cx)
            })
        {
            cx.background_executor().timer(step).await;
            waited += step;
        }
        cx.update(|cx| {
            presenting.set(false);
            if state.link.read(cx).quitting.get() {
                return;
            }
            let (script, quiet, is_initial) = match kind {
                PresentKind::Initial { script } => {
                    let quiet = script.is_some();
                    (script, quiet, true)
                }
                PresentKind::Reopen { quiet, .. } => (None, quiet, false),
            };
            if let Some(window) = cx
                .windows()
                .into_iter()
                .find(|window| window.downcast::<MainWindow>().is_some())
            {
                start_or_activate(script, quiet, window, cx);
                return;
            }
            // If Navigation discarded its parked state during the wait (for
            // example after a library switch or unlink), drop the pre-loaded
            // wall so Shell::new opens a fresh Library on the new library.
            if !preloaded_visit || state.nav.read(cx).has_saved() {
                opening.prepared = Some(wall);
            }
            let Ok(window) = open_main(opening, state, cx) else {
                if is_initial {
                    complain(format_args!("the window could not be opened"));
                    cx.quit();
                } else {
                    complain(format_args!("the window could not be opened again"));
                }
                return;
            };
            #[cfg(feature = "dev-tools")]
            if is_initial && cx.has_global::<sandbox::StartDevice>() {
                let _ = window.update(cx, |main, _, cx| {
                    main.shell
                        .update(cx, |shell, cx| shell.go(stage::Tab::Devices, cx));
                });
            }
            start_or_activate(script, quiet, window.into(), cx);
        });
    })
    .detach();
}

fn ready_to_present(wall: &gpui::Entity<Wall>, link: &gpui::Entity<link::Link>, cx: &App) -> bool {
    let link = link.read(cx);
    if link.quitting.get() {
        return true;
    }
    let wall = wall.read(cx);
    if wall.listed() || wall.confirmed_empty() || wall.handles_blank() {
        return true;
    }
    if link.preparing.is_some() {
        return true;
    }
    match &link.state {
        link::State::Connected(net) => !net.holds,
        link::State::Away { why, .. } => matches!(
            why,
            link::Why::NotRunning | link::Why::Incompatible | link::Why::Failed
        ),
        link::State::Looking => false,
    }
}

/// How the main window opens.
struct Opening {
    prepared: Option<gpui::Entity<Wall>>,
    display: Option<gpui::DisplayId>,
    width: f32,
    height: f32,
    /// The measure's fling, on the first window only.
    measure: Option<Measure>,
}

struct Measure {
    seconds: f32,
    out: Option<PathBuf>,
    seed: u64,
    label: String,
    stay: bool,
}

/// Opens the main window, at its first start and whenever the Dock asks for
/// one again after it was closed.
fn open_main(
    opening: Opening,
    state: AppState,
    cx: &mut App,
) -> gpui::Result<gpui::WindowHandle<MainWindow>> {
    let Opening {
        prepared,
        display,
        width,
        height,
        measure,
    } = opening;
    let bounds = Bounds::centered(display, size(px(width), px(height)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: display,
        window_min_size: Some(size(px(860.), px(560.))),
        // The name the system knows the window by, for its launcher
        // entry and icon on Linux (Wayland's app ID, X11's class).
        app_id: Some("dev.ritornel.desktop".into()),
        titlebar: Some(TitlebarOptions {
            title: Some(sandbox::title("Ritornel", cx)),
            appears_transparent: true,
            traffic_light_position: Some(point(px(20.), px(19.))),
        }),
        ..full_rate()
    };
    cx.open_window(options, move |window, cx| {
        // Light and dark follow the system appearance.
        theme::follow(window.appearance());
        window
            .observe_window_appearance(|window, _| {
                theme::follow(window.appearance());
                window.refresh();
            })
            .detach();
        let wall = prepared.unwrap_or_else(|| {
            cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx))
        });
        if let Some(measure) = measure {
            let wall = wall.clone();
            // Started once the first rows are in.
            window.on_next_frame(move |_, cx| {
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(measure::wait()).await;
                    wall.update(cx, |wall, cx| {
                        let fling = Fling::new(measure.seconds, measure.seed);
                        wall.stats.out = measure.out.clone();
                        wall.stats.label = measure.label.clone();
                        wall.stats.stay = measure.stay;
                        wall.start_fling(fling);
                        cx.notify();
                    });
                })
                .detach();
            });
        }
        cx.new(|cx| MainWindow::new(state, wall, window, cx))
    })
}

#[cfg(test)]
mod arg_tests {
    use super::parse_args;

    #[test]
    fn parse_args_gates_script_behind_dev_tools() {
        let res = parse_args(["--script".to_owned(), "wait 10; quit".to_owned()]);
        #[cfg(feature = "dev-tools")]
        {
            assert!(res.is_ok(), "dev-tools build should accept --script");
            assert_eq!(
                res.ok().and_then(|args| args.script).as_deref(),
                Some("wait 10; quit")
            );
        }
        #[cfg(not(feature = "dev-tools"))]
        {
            assert!(
                res.as_ref()
                    .err()
                    .is_some_and(|err| err.contains("dev-tools")),
                "default build should reject --script with a dev-tools hint"
            );
        }
    }

    #[test]
    fn opening_a_device_in_a_sandbox_does_not_enable_scripting() -> Result<(), String> {
        let parsed = |list: &[&str]| parse_args(list.iter().map(|&arg| arg.to_owned()));
        assert!(parsed(&["--open-device", "Mini"]).is_err());
        #[cfg(feature = "dev-tools")]
        {
            let args = parsed(&[
                "--sandbox",
                "Preview",
                "--data-dir",
                "/invented",
                "--open-device",
                "Mini",
            ])?;
            assert!(args.script.is_none());
            assert_eq!(args.open_device.as_deref(), Some("Mini"));
        }
        Ok(())
    }

    #[test]
    fn sandbox_needs_a_data_dir_and_dev_tools() {
        let parsed = |list: &[&str]| parse_args(list.iter().map(|&arg| arg.to_owned()));
        assert!(parsed(&["--sandbox", "tones"]).is_err());
        assert!(parsed(&["--sandbox", " ", "--data-dir", "/invented"]).is_err());
        let whole = parsed(&["--sandbox", "tones", "--data-dir", "/invented"]);
        assert_eq!(
            whole.ok().and_then(|args| args.sandbox).as_deref(),
            cfg!(feature = "dev-tools").then_some("tones")
        );
    }
}

#[cfg(test)]
mod reopen_tests {
    use futures::FutureExt as _;

    use super::*;
    use crate::stage::{Place as _, Tab};

    fn test_opening() -> Opening {
        Opening {
            prepared: None,
            display: None,
            width: 1100.,
            height: 700.,
            measure: None,
        }
    }

    #[gpui::test]
    fn reopening_with_settings_open_restores_main_window_and_keeps_settings(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::places::tests::{Answers, hub, until};
        use serde_json::json;

        cx.executor().allow_parking();
        let answers = Answers::default();
        {
            let mut q = answers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q.push_back(("sources.list".into(), Ok(json!({ "sources": [] }))));
            q.push_back((
                "lastfm.status".into(),
                Ok(json!({
                    "configured": false,
                    "connected": false,
                    "enabled": false,
                    "pending": 0,
                    "failed": 0
                })),
            ));
        }
        let (net, _) = hub(Vec::new(), answers);
        let net = std::sync::Arc::new(net);
        let link = cx.update(crate::link::unlinked);
        link.update(cx, |link, cx| {
            link.state = crate::link::State::Connected(std::sync::Arc::clone(&net));
            cx.emit(crate::link::LinkEvent::Connected(std::sync::Arc::clone(
                &net,
            )));
        });
        let state = cx.update(|cx| {
            cx.set_global(remember::Looks::remembered());
            let state = AppState::new(link.clone(), cx);
            settings::install(link.clone(), true, cx);
            state
        });

        let main1 = cx
            .update(|cx| open_main(test_opening(), state.clone(), cx))
            .unwrap_or_else(|e| unreachable!("open main window: {e}"));
        let shell1 = main1
            .read_with(cx, |root, _| root.shell.clone())
            .unwrap_or_else(|e| unreachable!("read shell: {e}"));
        shell1.update(cx, |s, cx| s.go(Tab::History, cx));
        cx.run_until_parked();

        // Open Settings alongside the main window.
        cx.update(|cx| settings::open(Some(settings::Section::Appearance), cx));
        until(cx, "Settings window opened", |cx| {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(20));
            cx.update(|cx| cx.windows().len()) == 2
        });
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);

        // Close MainWindow while Settings stays open.
        let _ = cx.update_window(main1.into(), |_, window, _| window.remove_window());
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        assert!(
            cx.update(|cx| cx
                .windows()
                .into_iter()
                .all(|w| w.downcast::<MainWindow>().is_none())),
            "only Settings remains open"
        );
        assert!(state.nav.read_with(cx, |nav, _| nav.has_saved()));

        // Mutate Appearance Looks while MainWindow is closed.
        cx.update(|cx| remember::set_letters(false, cx));

        // Reopen from Dock: MainWindow returns on History while Settings stays open.
        let presenting = Rc::new(Cell::new(false));
        cx.update(|cx| reopen_main(test_opening(), &state, &presenting, true, cx));
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);
        let main2 = cx
            .update(|cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|w| w.downcast::<MainWindow>())
            })
            .unwrap_or_else(|| unreachable!("reopen opened a MainWindow"));
        let shell2 = main2
            .read_with(cx, |root, _| root.shell.clone())
            .unwrap_or_else(|e| unreachable!("read reopened shell: {e}"));
        assert!(shell2.read_with(cx, |s, _| s.pages.current().tab() == Tab::History));
        assert!(shell2.read_with(cx, |s, _| s.pages.can_move(gpui::NavigationDirection::Back)));
        assert!(!cx.update(|cx| remember::looks(cx).letters));

        // Calling reopen while MainWindow is already open does not open a second one.
        cx.update(|cx| reopen_main(test_opening(), &state, &presenting, true, cx));
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);
    }

    #[gpui::test]
    fn quitting_with_no_window_open_blocks_reopen(cx: &mut gpui::TestAppContext) {
        let link = cx.update(crate::link::unlinked);
        let (tx, rx) = futures::channel::oneshot::channel::<()>();
        let stop: link::ServerStop = async move {
            let _ = rx.await;
        }
        .boxed()
        .shared();
        let state = cx.update(|cx| {
            cx.set_global(remember::Looks::remembered());
            let state = AppState::new(link.clone(), cx);
            install_quit(stop, link.read(cx).quitting.clone(), cx);
            state
        });

        let main1 = cx
            .update(|cx| open_main(test_opening(), state.clone(), cx))
            .unwrap_or_else(|e| unreachable!("open main window: {e}"));
        let shell1 = main1
            .read_with(cx, |root, _| root.shell.clone())
            .unwrap_or_else(|e| unreachable!("read shell: {e}"));
        shell1.update(cx, |s, cx| s.go(Tab::History, cx));
        cx.run_until_parked();

        // Close the main window so zero windows remain open and navigation is parked.
        let _ = cx.update_window(main1.into(), |_, window, _| window.remove_window());
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows().is_empty()));
        assert!(state.nav.read_with(cx, |nav, _| nav.has_saved()));

        // Dispatch Quit while zero windows are open.
        cx.update(|cx| cx.dispatch_action(&frame::Quit));
        cx.run_until_parked();
        assert!(state.link.read_with(cx, |link, _| link.quitting.get()));

        // Reopen while Quit is in progress must not open a window.
        let presenting = Rc::new(Cell::new(false));
        cx.update(|cx| reopen_main(test_opening(), &state, &presenting, true, cx));
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows().is_empty()));

        let _ = tx.send(());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn quit_during_present_wait_opens_no_window(cx: &mut gpui::TestAppContext) {
        let link = cx.update(crate::link::unlinked);
        let (tx, rx) = futures::channel::oneshot::channel::<()>();
        let stop: link::ServerStop = async move {
            let _ = rx.await;
        }
        .boxed()
        .shared();
        let state = cx.update(|cx| {
            cx.set_global(remember::Looks::remembered());
            let state = AppState::new(link.clone(), cx);
            install_quit(stop, link.read(cx).quitting.clone(), cx);
            state
        });
        let presenting = Rc::new(Cell::new(true));
        cx.update(|cx| {
            present_wall(
                test_opening(),
                state.clone(),
                PresentKind::Initial { script: None },
                presenting.clone(),
                cx,
            );
        });
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows().is_empty()));

        // Quit arrives while present_wall() is still waiting on the first list.
        cx.update(|cx| cx.dispatch_action(&frame::Quit));
        cx.executor()
            .advance_clock(launch::PRESENT_WAIT + std::time::Duration::from_millis(20));
        cx.run_until_parked();
        assert!(!presenting.get());
        assert!(
            cx.update(|cx| cx.windows().is_empty()),
            "Quit during the pre-present wait must open no window"
        );

        let _ = tx.send(());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn reopen_during_present_wait_opens_only_one_main_window(cx: &mut gpui::TestAppContext) {
        let link = cx.update(crate::link::unlinked);
        let state = cx.update(|cx| {
            cx.set_global(remember::Looks::remembered());
            AppState::new(link.clone(), cx)
        });
        let presenting = Rc::new(Cell::new(true));
        cx.update(|cx| {
            present_wall(
                test_opening(),
                state.clone(),
                PresentKind::Initial { script: None },
                presenting.clone(),
                cx,
            );
        });
        cx.run_until_parked();

        // Even if reopen fires while present_wall() is pending, only one MainWindow opens.
        cx.update(|cx| reopen_main(test_opening(), &state, &presenting, true, cx));
        cx.executor()
            .advance_clock(launch::PRESENT_WAIT + std::time::Duration::from_millis(20));
        cx.run_until_parked();
        assert!(!presenting.get());
        let main_count = cx.update(|cx| {
            cx.windows()
                .into_iter()
                .filter(|w| w.downcast::<MainWindow>().is_some())
                .count()
        });
        assert_eq!(main_count, 1, "present must not open a second MainWindow");
    }

    #[gpui::test]
    fn reopening_on_connected_library_draws_library_on_first_frame_without_looking(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::places::tests::until;
        use crate::shell::reopen_tests::{close_window, draw_window, flush_client, setup_hub};
        use ritornel_contract::{Id, LibraryId};

        let lib = LibraryId::from(Id::from_bytes([51; 16]));
        let artist_id = Id::from_bytes([52; 16]);
        let (state, fake) = setup_hub(lib, cx);
        fake.edit(|s| s.wall_albums = Some((artist_id, 40)));
        cx.update(|cx| cx.set_global(remember::Looks::remembered()));

        let main1 = cx
            .update(|cx| open_main(test_opening(), state.clone(), cx))
            .unwrap_or_else(|e| unreachable!("open main window: {e}"));
        let wall1 = main1
            .read_with(cx, |root, cx| root.shell.read(cx).wall.clone())
            .unwrap_or_else(|e| unreachable!("read wall1: {e}"));
        // Switch to Albums, open filters, select a tile, and scroll so Visit captures all of them.
        wall1.update(cx, |w, cx| w.collection(wall::WallKind::Albums, cx));
        until(cx, "wall1 loaded 40 albums", |cx| {
            wall1.update(cx, |w, _| w.ready() && w.row(39).is_some())
        });
        cx.simulate_window_resize(main1.into(), size(px(1200.), px(720.)));
        draw_window(main1, cx);
        wall1.update(cx, |w, cx| {
            w.toggle_filters(cx);
            w.top = 560.;
            cx.notify();
        });
        draw_window(main1, cx);
        // Select a tile via keyboard arrow right.
        let _ = cx.update_window(main1.into(), |_, window, cx| {
            wall1.update(cx, |w, cx| {
                let _ = w.key(
                    &gpui::KeyDownEvent {
                        keystroke: gpui::Keystroke::parse("right")
                            .unwrap_or_else(|e| unreachable!("keystroke: {e}")),
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            });
        });
        draw_window(main1, cx);
        let old_top = wall1.read_with(cx, |w, _| w.top);
        let selected_before = wall1.read_with(cx, |w, _| w.selected_id());
        assert!(old_top >= 500.);
        assert!(selected_before.is_some(), "expected a keyboard selection");

        // Close MainWindow without quitting; shift the anchored album to index 28.
        close_window(main1, cx);
        // Or this handle would keep the closed window's wall reading.
        drop(wall1);
        assert!(cx.update(|cx| cx.windows().is_empty()));
        let wall_opens = || {
            fake.asked
                .of("albums.list")
                .into_iter()
                .filter(|params| {
                    params
                        .get("includeSections")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                })
                .count()
        };
        let opens_before = wall_opens();
        fake.edit(|s| {
            s.revision = 2;
            s.locate_index = Some(28);
        });

        let locates_before = fake.asked.of("albums.locate").len();
        let presenting = Rc::new(Cell::new(false));
        cx.update(|cx| reopen_main(test_opening(), &state, &presenting, true, cx));
        // Let the pre-loaded wall finish list + anchor/selection locates before stepping the wait.
        until(cx, "pre-loaded wall finished list and locates", |_| {
            wall_opens() > opens_before
                && fake.asked.of("albums.locate").len() >= locates_before + 2
        });
        let net = state
            .link
            .read_with(cx, |l, _| l.net())
            .unwrap_or_else(|| unreachable!("connected net"));
        flush_client(&net.client, cx);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(10));
        cx.run_until_parked();

        let main2 = cx
            .update(|cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|w| w.downcast::<MainWindow>())
            })
            .unwrap_or_else(|| unreachable!("reopened MainWindow presented on first poll"));
        cx.simulate_window_resize(main2.into(), size(px(1200.), px(720.)));
        draw_window(main2, cx);

        let (scene, listed, kind, panel_width, selected_after) = main2
            .read_with(cx, |root, cx| {
                let shell = root.shell.read(cx);
                let wall = shell.wall.read(cx);
                (
                    shell.launch_scene().clone(),
                    wall.listed(),
                    wall.kind,
                    wall.filter_panel_width(),
                    wall.selected_id(),
                )
            })
            .unwrap_or_else(|e| unreachable!("read reopened state: {e}"));
        assert_eq!(
            scene,
            launch::Scene::Ready,
            "reopened window on a connected app must draw Library on frame 1, not Looking/Loading"
        );
        assert!(listed);
        assert_eq!(kind, wall::WallKind::Albums);
        assert_eq!(
            wall_opens() - opens_before,
            1,
            "reopen must pre-load the parked visit once without re-fetching on Shell::new handoff"
        );
        assert_eq!(
            selected_after, selected_before,
            "reopen through Dock must preserve keyboard selection"
        );
        assert!(
            (panel_width - 204.).abs() < 0.5,
            "open filter panel must snap to 204 px on reopen (got {panel_width})"
        );
        let wall2 = main2
            .read_with(cx, |root, cx| root.shell.read(cx).wall.clone())
            .unwrap_or_else(|e| unreachable!("read wall2: {e}"));
        until(cx, "wall2 settled relocated offset", |cx| {
            draw_window(main2, cx);
            wall2.read_with(cx, |w, _| w.top > old_top + 100.)
        });
        close_window(main2, cx);
    }

    #[gpui::test]
    fn reopening_on_slow_connected_server_never_shows_looking_for_the_server(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (send, _calls) = tokio::sync::mpsc::channel::<String>(64);
        let (_answers, receive) = tokio::sync::mpsc::channel(64);
        let client = {
            let _rt = crate::net::rt().enter();
            std::sync::Arc::new(ritornel_client::Client::over_memory(send, receive))
        };
        let net = std::sync::Arc::new(crate::net::Net::satellite(client, true));
        let link = cx.update(crate::link::unlinked);
        link.update(cx, |link, cx| {
            link.state = crate::link::State::Connected(std::sync::Arc::clone(&net));
            cx.emit(crate::link::LinkEvent::Connected(std::sync::Arc::clone(
                &net,
            )));
        });
        let state = cx.update(|cx| {
            cx.set_global(remember::Looks::remembered());
            AppState::new(link.clone(), cx)
        });

        let presenting = Rc::new(Cell::new(false));
        cx.update(|cx| reopen_main(test_opening(), &state, &presenting, true, cx));
        cx.executor()
            .advance_clock(launch::PRESENT_WAIT + std::time::Duration::from_millis(20));
        cx.run_until_parked();

        let main = cx
            .update(|cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|w| w.downcast::<MainWindow>())
            })
            .unwrap_or_else(|| unreachable!("reopened MainWindow after timeout"));
        let _ = cx.update_window(main.into(), |_, window, _| window.refresh());
        cx.run_until_parked();

        let scene = main
            .read_with(cx, |root, cx| root.shell.read(cx).launch_scene().clone())
            .unwrap_or_else(|e| unreachable!("read launch scene: {e}"));
        assert!(
            matches!(scene, launch::Scene::Loading { .. }),
            "slow reopen while already connected must show Loading, never Looking: got {scene:?}"
        );
    }

    #[gpui::test]
    fn reopening_discards_preloaded_visit_when_library_switches_during_wait(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::places::tests::until;
        use crate::shell::reopen_tests::{close_window, draw_window, setup_hub};
        use ritornel_contract::{Id, LibraryId, RecordType, ServerRole};

        let make_filtered_albums_visit = |cx: &mut gpui::TestAppContext,
                                          lib_byte: u8|
         -> (AppState, std::sync::Arc<crate::net::Net>) {
            let lib1 = LibraryId::from(Id::from_bytes([lib_byte; 16]));
            let artist_id = Id::from_bytes([lib_byte + 1; 16]);
            let (state, fake) = setup_hub(lib1, cx);
            fake.edit(|s| s.wall_albums = Some((artist_id, 40)));
            cx.update(|cx| cx.set_global(remember::Looks::remembered()));

            let main1 = cx
                .update(|cx| open_main(test_opening(), state.clone(), cx))
                .unwrap_or_else(|e| unreachable!("open main window: {e}"));
            let wall1 = main1
                .read_with(cx, |root, cx| root.shell.read(cx).wall.clone())
                .unwrap_or_else(|e| unreachable!("read wall1: {e}"));
            wall1.update(cx, |w, cx| {
                let _ = w.by_release(RecordType::Ep, cx);
            });
            until(cx, "filtered albums listed", |cx| {
                wall1.update(cx, |w, _| w.ready() && w.filter_count() == 1)
            });
            cx.simulate_window_resize(main1.into(), size(px(1200.), px(720.)));
            draw_window(main1, cx);
            let _ = cx.update_window(main1.into(), |_, window, cx| {
                wall1.update(cx, |w, cx| {
                    let _ = w.key(
                        &gpui::KeyDownEvent {
                            keystroke: gpui::Keystroke::parse("right")
                                .unwrap_or_else(|e| unreachable!("keystroke: {e}")),
                            is_held: false,
                            prefer_character_input: false,
                        },
                        window,
                        cx,
                    );
                });
            });
            assert!(wall1.read_with(cx, |w, _| w.selected_id().is_some()));
            close_window(main1, cx);
            assert!(state.nav.read_with(cx, |nav, _| nav.has_saved()));

            let (send, _calls) = tokio::sync::mpsc::channel::<String>(64);
            let (_answers, receive) = tokio::sync::mpsc::channel(64);
            let client2 = {
                let _rt = crate::net::rt().enter();
                std::sync::Arc::new(ritornel_client::Client::over_memory(send, receive))
            };
            let lib2 = LibraryId::from(Id::from_bytes([lib_byte + 10; 16]));
            let net2 = std::sync::Arc::new(
                crate::net::Net::test_session(client2, ServerRole::Hub).with_library_id(lib2),
            );
            (state, net2)
        };

        // Case 1: Restated event switches libraries during the pre-present reopen wait.
        let (state, net2) = make_filtered_albums_visit(cx, 61);
        let presenting = Rc::new(Cell::new(false));
        cx.update(|cx| reopen_main(test_opening(), &state, &presenting, true, cx));
        state.link.update(cx, |link, cx| {
            link.state = crate::link::State::Connected(std::sync::Arc::clone(&net2));
            cx.emit(crate::link::LinkEvent::Restated(std::sync::Arc::clone(
                &net2,
            )));
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(10));
        cx.run_until_parked();
        let main2 = cx
            .update(|cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|w| w.downcast::<MainWindow>())
            })
            .unwrap_or_else(|| unreachable!("reopened MainWindow after Restated library switch"));
        draw_window(main2, cx);
        let (filters, selected, panel_width) = main2
            .read_with(cx, |root, cx| {
                let w = root.shell.read(cx).wall.read(cx);
                (w.filter_count(), w.selected_id(), w.filter_panel_width())
            })
            .unwrap_or_else(|e| unreachable!("read wall2: {e}"));
        assert_eq!(filters, 0, "new library must not inherit previous filters");
        assert!(selected.is_none(), "new library must not inherit selection");
        assert_eq!(
            panel_width, 0.,
            "new library must not open previous filters"
        );
        close_window(main2, cx);

        // Case 2: Disconnect + Connected to another library during the pre-present reopen wait.
        let (state, net3) = make_filtered_albums_visit(cx, 81);
        let presenting = Rc::new(Cell::new(false));
        cx.update(|cx| reopen_main(test_opening(), &state, &presenting, true, cx));
        state.link.update(cx, |link, cx| {
            link.state = crate::link::State::Looking;
            cx.emit(crate::link::LinkEvent::Away);
            link.state = crate::link::State::Connected(std::sync::Arc::clone(&net3));
            cx.emit(crate::link::LinkEvent::Connected(std::sync::Arc::clone(
                &net3,
            )));
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(10));
        cx.run_until_parked();
        let main3 = cx
            .update(|cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|w| w.downcast::<MainWindow>())
            })
            .unwrap_or_else(|| unreachable!("reopened MainWindow after reconnect library switch"));
        draw_window(main3, cx);
        let (filters, selected, panel_width) = main3
            .read_with(cx, |root, cx| {
                let w = root.shell.read(cx).wall.read(cx);
                (w.filter_count(), w.selected_id(), w.filter_panel_width())
            })
            .unwrap_or_else(|e| unreachable!("read wall3: {e}"));
        assert_eq!(filters, 0, "reconnected new library must drop old filters");
        assert!(
            selected.is_none(),
            "reconnected new library must drop selection"
        );
        assert_eq!(
            panel_width, 0.,
            "reconnected new library must close filters"
        );
        close_window(main3, cx);
    }
}

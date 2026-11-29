//! Linux: everything is the fallback's but the server the app starts and
//! the accent and motion preferences, which the desktop portal names.
//!
//! Closing the window ends the app here, as it does on Linux, and must not
//! stop what is playing. So the server is not held by a pipe, as the
//! launcher's is (`ritornel_client::launch`): it is started apart from the
//! app, in a session of its own with nothing of the app's open in it, and
//! outlives it however it ends. It carries a mark in its environment, by
//! which a later run of the app knows it started it: Quit stops a server
//! with the mark, and leaves any other running.

// The session and the signals are reached through `unsafe`, each block
// saying why it is sound.
#![allow(unsafe_code)]

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ritornel_client::launch::Program;

pub(crate) use super::fallback::{
    CHROME, CONTROL_ACCENT, FEEL, FITTING_SHOWS, KEYS, SHOW_FOLDER, THIS_COMPUTER,
    bring_forward_quietly, choose_folder, dismiss_menu, fit_window, footprint, forget_main_window,
    give_back, hold_appearance, keep_out_of_the_dock, key_text, locale, main_window, memory_line,
    pop_up_menu, screenshot, scroll_details, settings_dir, swiped_back,
};

thread_local! {
    static REDUCE_MOTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn reduce_motion() -> bool {
    REDUCE_MOTION.get()
}

/// Read the portal asynchronously on the background executor, then follow
/// changes for the app's lifetime. Drawing a frame only reads the last
/// preference received on the UI thread.
pub(crate) fn start(cx: &mut gpui::App) {
    use futures::StreamExt;

    let (sender, mut readings) = futures::channel::mpsc::unbounded();
    let executor = cx.background_executor().clone();
    cx.background_executor()
        .spawn(async move {
            let _ = listen_reduced_motion(sender, executor).await;
        })
        .detach();
    cx.spawn(async move |cx| {
        while let Some(reduced) = readings.next().await {
            if REDUCE_MOTION.replace(reduced) != reduced {
                cx.update(|cx| cx.refresh_windows());
            }
        }
    })
    .detach();
}

async fn listen_reduced_motion(
    sender: futures::channel::mpsc::UnboundedSender<bool>,
    executor: gpui::BackgroundExecutor,
) -> ashpd::Result<()> {
    use ashpd::desktop::settings::{ReducedMotion, Settings};
    use futures::StreamExt;
    use gpui::FutureExt;

    let wait = Duration::from_secs(2);
    let Ok(settings) = Settings::new().with_timeout(wait, &executor).await else {
        return Ok(());
    };
    let settings = settings?;
    // Read once listening, so no change is missed between the two.
    let changes = settings
        .receive_reduced_motion_changed()
        .with_timeout(wait, &executor)
        .await;
    if let Ok(Ok(value)) = settings
        .reduced_motion()
        .with_timeout(wait, &executor)
        .await
    {
        let _ = sender.unbounded_send(value == ReducedMotion::ReducedMotion);
    }
    if let Ok(Ok(changes)) = changes {
        let mut changes = std::pin::pin!(changes);
        while let Some(value) = changes.next().await {
            if sender
                .unbounded_send(value == ReducedMotion::ReducedMotion)
                .is_err()
            {
                break;
            }
        }
    }
    Ok(())
}

/// The server outlives the app.
pub(crate) const SERVER_APART: bool = true;

/// Where the desktop portal keeps the accent.
const APPEARANCE: (&str, &str) = ("org.freedesktop.appearance", "accent-color");

/// The accent the desktop names through its portal's settings (GNOME's and
/// KDE's do), read now and again as it changes. Without a portal, or with
/// one that has no accent, the app keeps its own, and nothing is said.
/// The portal is listened to on GPUI's background executor, as GPUI
/// listens to it for light and dark, until this is let go.
pub(crate) fn accents(cx: &gpui::App) -> super::Accents {
    let (sender, readings) = futures::channel::mpsc::unbounded();
    let listening = cx.background_executor().spawn(async move {
        // Any failure leaves the accent as it is.
        let _ = listen(sender).await;
    });
    super::Accents::new(readings, listening)
}

async fn listen(
    sender: futures::channel::mpsc::UnboundedSender<Option<gpui::Rgba>>,
) -> ashpd::Result<()> {
    use futures::StreamExt;

    let settings = ashpd::desktop::settings::Settings::new().await?;
    let (namespace, key) = APPEARANCE;
    // Read once listening, so no change is missed between the two.
    let mut changes = settings
        .receive_setting_changed_with_args::<(f64, f64, f64)>(namespace, key)
        .await?;
    if let Ok(accent) = settings.read(namespace, key).await {
        let _ = sender.unbounded_send(crate::accent::from_portal(accent));
    }
    while let Some(change) = changes.next().await {
        let accent = change.ok().and_then(crate::accent::from_portal);
        if sender.unbounded_send(accent).is_err() {
            break;
        }
    }
    Ok(())
}

/// The mark in a server's environment that says the app started it.
const MARK: (&str, &str) = ("RITORNEL_STARTED_BY_APP", "1");

/// Starts `program` serving `data_dir`, apart from the app: in a session of
/// its own, with its standard streams on nothing, so that no hangup, signal
/// to the app's group or closed pipe reaches it. It is found once it is up.
pub(crate) fn start_server(program: &Program, data_dir: &Path) -> std::io::Result<Child> {
    let mut command = Command::new(&program.path);
    command
        .arg("serve")
        .arg("--data-dir")
        .arg(data_dir)
        .args(&program.args)
        .envs(program.env.iter().map(|(name, value)| (name, value)))
        .env(MARK.0, MARK.1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid` is async-signal-safe and touches no memory; it runs
    // in the child between fork and exec, where nothing else does.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Whether the process `pid` is a server the app started.
pub(crate) fn started_here(pid: u32) -> bool {
    let mark = format!("{}={}", MARK.0, MARK.1);
    std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environ| {
        environ
            .split(|byte| *byte == 0)
            .any(|each| each == mark.as_bytes())
    })
}

/// Asks the server `pid` to stop, as a signal to it does, waits up to
/// `wait` for it to end, and kills it if it has not. What it keeps is
/// durable, so a kill loses only what a crash would.
pub(crate) fn stop_server(pid: u32, wait: Duration) {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return;
    };
    // SAFETY: `kill` takes plain integers and touches no memory.
    let signal = |signal| unsafe { libc::kill(pid, signal) };
    if signal(libc::SIGTERM) != 0 {
        return;
    }
    let deadline = Instant::now() + wait;
    // Signal 0 asks only whether it is there.
    while signal(0) == 0 {
        if Instant::now() >= deadline {
            signal(libc::SIGKILL);
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

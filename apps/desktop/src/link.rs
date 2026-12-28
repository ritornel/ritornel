//! Finding the server, and finding it again ("Workspace and server
//! connection" in docs/internals/desktop.md).
//!
//! The data directory comes from `--data-dir`, `RITORNEL_DATA_DIR`, or the
//! system's default. A `ritornel-server` beside the program is started when
//! none is running. Without a bundled server, or on a sandbox, the app only
//! finds one.
//! Where the server outlives the app (`platform::SERVER_APART`), it is
//! started apart from it, and Quit stops it on this run or a later one.
//! Elsewhere the launcher holds it, and it
//! stops when the app ends. While there is no server it keeps looking, a
//! little less often each time up to every two seconds, and explains why;
//! "Look again" looks at once. A server that fails to start is not started
//! again until "Look again": until then the app only finds one, such as one
//! started by hand. A session that ends is "lost", and looked for again.
//! Until there is a session it also watches for what a server that holds
//! the directory says it is preparing (`preparing.json`), such as updating
//! the library after an upgrade, so that the window can say so.

use std::cell::Cell;
use std::path::Path;
use std::process::Child;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use gpui::{AppContext, Context, EventEmitter, Task};
use ritornel_client::launch::{Launcher, Program};
use ritornel_client::local::LocalServer;
use ritornel_client::{Error, EventError, EventReceiver, NotRunning, local};
use ritornel_contract::local::PreparingStatus;
use ritornel_contract::methods::{Focus, ServerStatus};
use ritornel_contract::{Event, FocusParams, LibraryChange, LibrarySubject, NoParams};

use crate::logs;
use crate::net::{Net, rt};
use crate::theme::Status;
use serde_json::json;

/// Why there is no server to talk to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    NotRunning,
    Starting,
    Unreachable,
    Incompatible,
    Lost,
    Failed,
}

impl Why {
    fn of(error: &Error) -> Self {
        match error {
            Error::NotRunning { why, .. } => match why {
                NotRunning::NoServerJson | NotRunning::Killed => Self::NotRunning,
                NotRunning::Starting => Self::Starting,
                NotRunning::NoAnswer(_) | NotRunning::AnotherServer(_) => Self::Unreachable,
            },
            Error::Transport(_) | Error::Timeout { .. } | Error::Refused { .. } => {
                Self::Unreachable
            }
            Error::ContractVersion { .. } => Self::Incompatible,
            _ => Self::Failed,
        }
    }

    /// What the Library page says, and whether looking again is worth offering.
    pub(crate) fn words(self) -> (&'static str, &'static str, bool) {
        match self {
            Self::NotRunning => (
                "No server is running.",
                "Ritornel plays from a server on this computer. Start one, and this window \
                    will find it.",
                true,
            ),
            Self::Starting => (
                "The server is starting.",
                "It has not said where it listens yet. This takes a moment.",
                false,
            ),
            Self::Unreachable => (
                "The server is not answering.",
                "One is running on this computer, but it could not be reached. It may be stopping.",
                true,
            ),
            Self::Incompatible => (
                "The server is from another release.",
                "This app and the server cannot talk to each other. Use the two from one release.",
                true,
            ),
            Self::Lost => (
                "The connection was lost.",
                "Looking for the server again.",
                false,
            ),
            Self::Failed => (
                "The server could not be found.",
                "Something went wrong while looking for it.",
                true,
            ),
        }
    }
}

/// What the title bar says while there is no session, and its status:
/// working while the server prepares the library, while it is looked for
/// (at first, after the connection was lost, or when asked to look again),
/// and while it starts; failed when there is no server, or none that
/// answers or that the app can talk to. `looking` is the look the app
/// makes at first and when asked, not the quiet retries between, so a
/// failure stays said until someone asks again.
fn unconnected(
    preparing: Option<&PreparingStatus>,
    state: &State,
    looking: bool,
) -> (&'static str, Status) {
    match (preparing, state) {
        (Some(_), _) => ("Updating your library…", Status::Working),
        (None, _) if looking => ("Connecting…", Status::Working),
        (
            None,
            State::Looking
            | State::Away {
                why: Why::Starting | Why::Lost,
                ..
            },
        ) => ("Connecting…", Status::Working),
        _ => ("Not connected", Status::Fail),
    }
}

#[derive(Clone)]
pub(crate) enum State {
    /// Looking, for the first time.
    Looking,
    Connected(Arc<Net>),
    Away {
        why: Why,
        /// One line that says what happened, when there is more to say than `why`.
        message: Option<String>,
        data_dir: Option<String>,
    },
}

/// What the link tells whoever follows it.
#[derive(Clone)]
pub(crate) enum LinkEvent {
    /// A session began: everything is read again through it.
    Connected(Arc<Net>),
    /// The session ended, or none could be had.
    Away,
    /// Something the server sent.
    Server(Event),
    /// The same session, with what the server now says of itself: its
    /// name, its role, and whether it holds a library.
    Restated(Arc<Net>),
}

pub(crate) struct Link {
    pub(crate) state: State,
    /// Shared with the native Quit handler, which can run outside a GPUI update.
    pub(crate) quitting: Rc<Cell<bool>>,
    launcher: Option<Arc<Launcher>>,
    /// The server to start apart from the app, where it outlives it.
    apart: Option<Arc<Program>>,
    pending: Arc<Mutex<Pending>>,
    /// Whether a look is under way, for "Looking…".
    pub(crate) looking: bool,
    /// Why the last start failed. While it is said, looking only finds,
    /// until "Look again" or a session.
    start_failed: Option<String>,
    attempt: Option<Task<()>>,
    /// Counts the reads of what the server says of itself, so that only
    /// the latest is kept.
    restating: u64,
    /// Whether an earlier WebSocket session connected during this run.
    connected_before: bool,
    /// What Settings tells the listener about quitting. Quit checks ownership in `stop_started`.
    stops_on_quit: bool,
    /// What the server holding the directory says it is preparing, while
    /// there is no session.
    pub(crate) preparing: Option<PreparingStatus>,
    /// Reads that again until there is a session.
    watching: Option<Task<()>>,
    /// The album or artist whose page is on screen.
    in_view: Option<LibrarySubject>,
    /// What this session was last told of it. `None` where that is not known, as after a
    /// call that failed.
    told: Option<Option<LibrarySubject>>,
    telling: Option<Task<()>>,
}

impl EventEmitter<LinkEvent> for Link {}

/// Only an open chooser needs to hear about offers. These can arrive
/// without a revision change and must not wake every library page.
pub(crate) struct OffersChanged;
impl EventEmitter<OffersChanged> for Link {}

/// The matches or credits of some albums may have changed, and nothing else that
/// an ordinary library page shows. Only a change to identification also affects
/// lookup counts and lists filtered by match, and it brings its library revision.
#[derive(Default)]
pub(crate) struct CreditsChanged {
    pub identification: Option<u64>,
}

impl EventEmitter<CreditsChanged> for Link {}

/// How long to wait before each look after one that found nothing. The
/// last repeats.
const BACKOFF_MS: [u64; 4] = [250, 500, 1000, 2000];

impl Link {
    fn empty(launcher: Option<Arc<Launcher>>, apart: Option<Arc<Program>>) -> Self {
        Self {
            state: State::Looking,
            quitting: Rc::default(),
            launcher,
            apart,
            pending: Arc::default(),
            looking: false,
            start_failed: None,
            attempt: None,
            restating: 0,
            connected_before: false,
            stops_on_quit: false,
            preparing: None,
            watching: None,
            in_view: None,
            told: Some(None),
            telling: None,
        }
    }

    pub(crate) fn new(data_dir: Option<&Path>, cx: &mut Context<Self>) -> Self {
        let env = |name: &str| std::env::var_os(name);
        let program = std::env::current_exe()
            .ok()
            .as_deref()
            .and_then(Path::parent)
            .map(|dir| dir.join(crate::platform::server_program()))
            // A sandbox's server is started for the app, never by it.
            .filter(|path| path.is_file() && !cx.has_global::<crate::sandbox::Sandbox>())
            .map(Program::new);
        let (held, apart) = if crate::platform::SERVER_APART {
            (None, program.map(Arc::new))
        } else {
            (program, None)
        };
        let launcher = local::data_dir(data_dir, &env)
            .ok()
            .map(|dir| Arc::new(Launcher::new(dir, held)));
        let mut link = Self::empty(launcher, apart);
        link.look(cx);
        link
    }

    pub(crate) fn net(&self) -> Option<Arc<Net>> {
        match &self.state {
            State::Connected(net) => Some(Arc::clone(net)),
            _ => None,
        }
    }

    /// The data directory the app looks in, if one could be worked out.
    pub(crate) fn data_dir(&self) -> Option<std::path::PathBuf> {
        self.launcher
            .as_ref()
            .map(|launcher| launcher.data_dir().to_path_buf())
    }

    /// Looks at once, as "Look again" does.
    pub(crate) fn look_again(&mut self, cx: &mut Context<Self>) {
        if matches!(self.state, State::Connected(_)) {
            return;
        }
        self.start_failed = None;
        self.look(cx);
    }

    /// A single shutdown shared by Quit and native termination. The worker starts
    /// on the first poll, so an ordinary window close can leave a detached server playing.
    pub(crate) fn stop_started(&self) -> ServerStop {
        let launcher = self.launcher.clone();
        let pending = self.pending.clone();
        async move {
            let stopped = rt().spawn_blocking(move || {
                let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
                let started = launcher.as_ref().and_then(|l| started_apart(l.data_dir()));
                if let Some(pid) = started {
                    pending.ready(pid);
                }
                pending.quit();
                drop(pending);
                if let Some(launcher) = launcher {
                    use ritornel_client::launch::{STOP_WAIT, Stopped};
                    match launcher.shutdown(STOP_WAIT) {
                        Some(Stopped::Exited(status)) => logs::server_exit(Ok(status)),
                        Some(Stopped::Killed) => {
                            logs::event("warn", "server shutdown timed out", json!({}))
                        }
                        None => {}
                    }
                }
                if let Some(pid) = started {
                    crate::platform::stop_server(pid, ritornel_client::launch::STOP_WAIT);
                }
            });
            if let Err(error) = stopped.await {
                crate::complain(format_args!("server shutdown worker failed: {error}"));
            }
        }
        .boxed()
        .shared()
    }

    /// Whether quitting the app stops the server it talks to, so that
    /// opening it again starts the server afresh: one it started. A server
    /// it found, such as the background service, runs on.
    pub(crate) fn quitting_stops_the_server(&self) -> bool {
        self.stops_on_quit
    }

    /// What the title bar says while there is no session, and its status.
    pub(crate) fn unconnected(&self) -> (&'static str, Status) {
        unconnected(self.preparing.as_ref(), &self.state, self.looking)
    }

    /// Reads what the server holding the directory says it is preparing,
    /// four times a second, until a session begins: a server the launcher
    /// waits for says nothing else until it listens.
    fn watch_preparing(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.data_dir() else { return };
        if self.watching.is_some() {
            return;
        }
        self.watching = Some(cx.spawn(async move |link, cx| {
            loop {
                let dir = dir.clone();
                let status = cx
                    .background_executor()
                    .spawn(async move { local::preparing(&dir) })
                    .await;
                let changed = link.update(cx, |link, cx| {
                    if link.preparing == status {
                        return;
                    }
                    // Done preparing, the server is about to listen: look
                    // now rather than at the end of a wait between looks.
                    let done = link.preparing.is_some() && status.is_none();
                    link.preparing = status;
                    if done && !link.looking && !matches!(link.state, State::Connected(_)) {
                        link.look(cx);
                    } else {
                        cx.notify();
                    }
                });
                if changed.is_err() {
                    return;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
            }
        }));
    }

    fn look(&mut self, cx: &mut Context<Self>) {
        if self.quitting.get() {
            return;
        }
        self.watch_preparing(cx);
        let Some(launcher) = self.launcher.clone() else {
            self.state = State::Away {
                why: Why::Failed,
                message: Some(Error::NoDataDir.to_string()),
                data_dir: None,
            };
            cx.emit(LinkEvent::Away);
            cx.notify();
            return;
        };
        self.looking = true;
        cx.notify();
        let apart = self.apart.clone();
        let pending = Arc::clone(&self.pending);
        let quitting = self.quitting.clone();
        // Dropping the attempt before stops the looking it was doing.
        self.attempt = Some(cx.spawn(async move |link, cx| {
            let mut tries = 0usize;
            let mut last_failure = None;
            while !quitting.get() {
                // After a start fails, looking only finds: a server that
                // fails once would fail again every two seconds.
                let Ok(launch) = link.update(cx, |link, _| link.start_failed.is_none()) else {
                    return;
                };
                let (launched, apart) = (Arc::clone(&launcher), apart.clone());
                let pending = Arc::clone(&pending);
                let found = rt()
                    .spawn(async move {
                        let server = if launch {
                            find_or_start(&launched, apart.as_deref(), &pending).await?
                        } else {
                            local::find(launched.data_dir()).await?
                        };
                        let (net, events) = Net::open(&server).await?;
                        let pid = server.pid();
                        let stops_on_quit =
                            launched.owned_pid() == Some(pid) || crate::platform::started_here(pid);
                        Ok::<_, Error>((net, events, stops_on_quit))
                    })
                    .await;
                if quitting.get() {
                    return;
                }
                let failed = match found {
                    Ok(Ok((net, events, stops_on_quit))) => {
                        let _ = link.update(cx, |link, cx| {
                            link.connected(Arc::new(net), events, stops_on_quit, cx);
                        });
                        return;
                    }
                    Ok(Err(error)) => error,
                    Err(join) => Error::Start(join.to_string()),
                };
                logs::connection_failure(&failed, &mut last_failure);
                let data_dir = launcher.data_dir().display().to_string();
                let away = link.update(cx, |link, cx| {
                    link.looking = false;
                    if matches!(failed, Error::Start(_)) {
                        link.start_failed = Some(failed.to_string());
                    }
                    // Why the start failed stays said while no server is found.
                    let (why, message) = match (Why::of(&failed), &link.start_failed) {
                        (Why::NotRunning, Some(said)) => (Why::Failed, Some(said.clone())),
                        // Show the error detail only when it is none of the
                        // known reasons; otherwise show where we looked.
                        (why, _) => (why, (why == Why::Failed).then(|| failed.to_string())),
                    };
                    link.state = State::Away {
                        why,
                        message,
                        data_dir: Some(data_dir),
                    };
                    cx.emit(LinkEvent::Away);
                    cx.notify();
                });
                if away.is_err() {
                    return;
                }
                let wait = BACKOFF_MS.get(tries).copied().unwrap_or(2000);
                tries += 1;
                cx.background_executor()
                    .timer(Duration::from_millis(wait))
                    .await;
            }
        }));
    }

    /// Reads again what the server says of itself, once it has said that
    /// changed, and hands on the session with it: a library made since it
    /// connected opens without connecting again.
    fn restate(&mut self, cx: &mut Context<Self>) {
        let State::Connected(net) = &self.state else {
            return;
        };
        let client = Arc::clone(&net.client);
        self.restating += 1;
        let asked = self.restating;
        let read = {
            let client = Arc::clone(&client);
            rt().spawn(async move { client.call::<ServerStatus>(&NoParams {}).await })
        };
        cx.spawn(async move |link, cx| {
            let Ok(Ok(status)) = read.await else { return };
            let _ = link.update(cx, |link, cx| {
                // Overtaken by a later read, or by another session.
                let State::Connected(net) = &link.state else {
                    return;
                };
                if link.restating != asked || !Arc::ptr_eq(&net.client, &client) {
                    return;
                }
                let net = Arc::new(net.restated(&status));
                link.state = State::Connected(Arc::clone(&net));
                link.say_when_quiet_ends(&net, cx);
                // A hub that was away may be there to tell now.
                link.tell_focus(cx);
                cx.emit(LinkEvent::Restated(net));
                cx.notify();
            });
        })
        .detach();
    }

    /// Notes whose page is on screen, for the hub to look up first
    /// ("Focus" in docs/internals/contract.md). `None` once it is left.
    pub(crate) fn focus(&mut self, subject: Option<LibrarySubject>, cx: &mut Context<Self>) {
        self.in_view = subject;
        self.tell_focus(cx);
    }

    /// Tells the server what is in view, one call at a time, so that the last
    /// one it hears is the page on screen however fast pages change.
    fn tell_focus(&mut self, cx: &mut Context<Self>) {
        let State::Connected(net) = &self.state else {
            return;
        };
        let subject = self.in_view;
        if self.telling.is_some() || self.told == Some(subject) || !net.client.can::<Focus>() {
            return;
        }
        let client = Arc::clone(&net.client);
        let call = rt().spawn(async move { client.call::<Focus>(&FocusParams { subject }).await });
        self.telling = Some(cx.spawn(async move |link, cx| {
            let is_told = matches!(call.await, Ok(Ok(_)));
            let _ = link.update(cx, |link, cx| {
                (link.told, link.telling) = (is_told.then_some(subject), None);
                // One that failed is said again once the server restates itself or
                // another page is shown, and not at once.
                if is_told || link.in_view != subject {
                    link.tell_focus(cx);
                }
            });
        }));
    }

    /// A hub that has just gone is not spoken of for a few seconds
    /// (`crate::away`). When those end and it is still away, the session is
    /// handed on again as it is, so that what says so is drawn.
    fn say_when_quiet_ends(&self, net: &Arc<Net>, cx: &mut Context<Self>) {
        let Some(away) = crate::away::away(net) else {
            return;
        };
        if away.wait_ms(crate::away::now_ms()).is_none() {
            return;
        }
        let net = Arc::clone(net);
        cx.spawn(async move |link, cx| {
            // The timer keeps time apart from the clock the absence is
            // dated by, and may end a moment early by it: it waits until
            // the absence may be said.
            while let Some(wait) = away.wait_ms(crate::away::now_ms()) {
                cx.background_executor()
                    .timer(Duration::from_millis(wait))
                    .await;
            }
            let _ = link.update(cx, |link, cx| {
                // Compare the status snapshot itself so a newer restate supersedes this timer.
                if let State::Connected(held) = &link.state
                    && Arc::ptr_eq(held, &net)
                {
                    cx.emit(LinkEvent::Restated(Arc::clone(&net)));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn connected(
        &mut self,
        net: Arc<Net>,
        mut events: EventReceiver,
        stops_on_quit: bool,
        cx: &mut Context<Self>,
    ) {
        net.client.observe_call_errors(logs::rpc_error);
        let message = if self.connected_before {
            "WebSocket reconnected"
        } else {
            "WebSocket connected"
        };
        self.connected_before = true;
        self.start_failed = None;
        self.stops_on_quit = stops_on_quit;
        logs::event("info", message, json!({}));
        self.looking = false;
        self.state = State::Connected(Arc::clone(&net));
        self.watching = None;
        self.preparing = None;
        self.say_when_quiet_ends(&net, cx);
        // A new session has nothing in view until it is told.
        (self.told, self.telling) = (Some(None), None);
        self.tell_focus(cx);
        cx.emit(LinkEvent::Connected(net));
        cx.notify();
        let quitting = self.quitting.clone();
        // Read directly from the bounded client event receiver on the foreground
        // executor so a stalled UI triggers lag recovery instead of buffering
        // without bound.
        self.attempt = Some(cx.spawn(async move |link, cx| {
            loop {
                let item = events.recv().await;
                if quitting.get() {
                    return;
                }
                let Some(item) = item else { break };
                let event = match item {
                    Ok(event) => event,
                    Err(EventError::Lagged { dropped }) => {
                        logs::event(
                            "warn",
                            "server events lagged; reconnecting",
                            json!({ "dropped": dropped }),
                        );
                        break;
                    }
                    Err(EventError::MalformedFrame { reason }) => {
                        logs::event(
                            "warn",
                            "malformed server event",
                            json!({ "reason": reason }),
                        );
                        continue;
                    }
                };
                if link.update(cx, |link, cx| link.forward(event, cx)).is_err() {
                    return;
                }
            }
            let _ = link.update(cx, |link, cx| {
                logs::event("warn", "WebSocket disconnected", json!({}));
                link.stops_on_quit = false;
                link.state = State::Away {
                    why: Why::Lost,
                    message: None,
                    data_dir: None,
                };
                cx.emit(LinkEvent::Away);
                cx.notify();
                link.look(cx);
            });
        }));
    }

    pub(crate) fn forward(&mut self, event: Event, cx: &mut Context<Self>) {
        if let Event::Library(change) = &event
            && change
                .changed
                .iter()
                .any(|of| matches!(of, LibraryChange::Artwork | LibraryChange::ArtworkOffers))
        {
            cx.emit(OffersChanged);
        }
        if is_of_lookups_alone(&event) {
            if let Event::Library(change) = &event
                && change.changed.iter().any(is_of_credits)
            {
                let identification = change
                    .changed
                    .contains(&LibraryChange::Identification)
                    .then_some(change.library_revision);
                cx.emit(CreditsChanged { identification });
            }
            return;
        }
        let restated = matches!(&event, Event::Servers(changed) if changed.server.is_this_server);
        cx.emit(LinkEvent::Server(event));
        if restated {
            self.restate(cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn connect(&mut self, net: Arc<Net>, events: EventReceiver, cx: &mut Context<Self>) {
        self.connected(net, events, false, cx);
    }
}

/// Whether a change is only to what albums are matched to, or to their credits.
pub(crate) fn is_of_credits(of: &LibraryChange) -> bool {
    matches!(of, LibraryChange::Identification | LibraryChange::Credits)
}

/// Whether an event says only that an album was matched, or a match decided
/// about, that its credits changed, or the covers that it can show. None of
/// these changes what the ordinary library pages show. A library whose albums
/// are being looked up sends one every half a minute.
fn is_of_lookups_alone(event: &Event) -> bool {
    let is_of_lookups =
        |of: &LibraryChange| is_of_credits(of) || *of == LibraryChange::ArtworkOffers;
    let Event::Library(event) = event else {
        return false;
    };
    !event.changed.is_empty() && event.changed.iter().all(is_of_lookups)
}

pub(crate) type ServerStop = Shared<BoxFuture<'static, ()>>;

/// The lock holder, if this desktop started it apart on this run or an earlier one.
fn started_apart(dir: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(dir.join(ritornel_contract::local::SERVER_LOCK)).ok()?;
    let holder = ritornel_contract::local::lock_holder(&text)?;
    crate::platform::started_here(holder).then_some(holder)
}

/// How long a server started apart has to come up.
const START_WITHIN: Duration = Duration::from_secs(10);

/// A detached child that has not announced itself yet. Explicit Quit and
/// starting the process take the same lock, including the spawn itself.
#[derive(Default)]
struct Pending {
    quitting: bool,
    child: Option<Child>,
    /// The held server whose successful start has already been logged.
    reported_held: Option<u32>,
}

impl Pending {
    fn start(&mut self, spawn: impl FnOnce() -> std::io::Result<Child>) -> Result<(), Error> {
        if self.quitting {
            return Err(Error::Start("Ritornel is quitting.".into()));
        }
        if let Some(child) = self.child.as_mut()
            && child
                .try_wait()
                .map_err(|err| Error::Start(err.to_string()))?
                .is_none()
        {
            return Ok(());
        }
        self.child = Some(spawn().map_err(|err| Error::Start(err.to_string()))?);
        Ok(())
    }

    fn ready(&mut self, pid: u32) {
        if self.child.as_ref().is_some_and(|child| child.id() != pid) {
            // Another server won the directory. Our child is no longer needed.
            self.stop_child();
        } else if let Some(mut child) = self.child.take() {
            logs::event("info", "server started", json!({"pid": pid}));
            let _ = std::thread::Builder::new()
                .name("server reaper".into())
                .spawn(move || logs::server_exit(child.wait()))
                .inspect_err(|err| {
                    logs::event(
                        "warn",
                        "server reaper could not start",
                        json!({"kind":err.kind().to_string()}),
                    )
                });
        }
    }

    fn stop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn quit(&mut self) {
        self.quitting = true;
        self.stop_child();
    }
}

/// Finds the server, or, with a program to start apart from the app and
/// none running, starts it and finds it once it is up. One that loses the
/// race to another ends, and the other is found.
async fn find_or_start(
    launcher: &Launcher,
    apart: Option<&Program>,
    pending: &Mutex<Pending>,
) -> Result<LocalServer, Error> {
    let pending = || pending.lock().unwrap_or_else(PoisonError::into_inner);
    // Forget a held process that has exited before a fresh launch can reuse its PID.
    pending()
        .reported_held
        .take_if(|pid| launcher.owned_pid() != Some(*pid));
    let error = match launcher.find_or_start().await {
        Ok(server) => {
            let pid = server.pid();
            let mut pending = pending();
            if launcher.owned_pid() == Some(pid) && pending.reported_held.replace(pid) != Some(pid)
            {
                logs::event("info", "server started", json!({"pid": pid}));
            }
            pending.ready(pid);
            return Ok(server);
        }
        Err(error) => error,
    };
    let (
        Error::NotRunning {
            why: NotRunning::NoServerJson | NotRunning::Killed,
            ..
        },
        Some(program),
    ) = (&error, apart)
    else {
        return Err(error);
    };
    pending().start(|| {
        crate::platform::start_server(program, launcher.data_dir()).map_err(|err| {
            std::io::Error::new(err.kind(), format!("{}: {err}", program.path.display()))
        })
    })?;
    let started = Instant::now();
    let mut ended = None;
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if ended.is_none() {
            let mut pending = pending();
            if let Some(child) = pending.child.as_mut() {
                ended = child.try_wait().ok().flatten();
            } else if pending.quitting {
                return Err(Error::Start("Ritornel is quitting.".into()));
            }
        }
        let lost_race = ended.is_some_and(|status| {
            status.code() == Some(i32::from(ritornel_contract::local::EXIT_IN_USE))
        });
        match launcher.find_or_start().await {
            Ok(server) => {
                pending().ready(server.pid());
                return Ok(server);
            }
            Err(_) if ended.is_some() && !lost_race => {
                let status = ended.map(|status| status.to_string()).unwrap_or_default();
                return Err(Error::Start(format!(
                    "the server ended before it was ready ({status})"
                )));
            }
            Err(error) if started.elapsed() >= START_WITHIN => return Err(error),
            Err(_) => {}
        }
    }
}

/// A link that never looks for a server, for unit tests.
#[cfg(test)]
impl Link {
    pub(crate) fn testing_empty() -> Self {
        Self::empty(None, None)
    }
}

/// A link that never looks for a server, for tests of views that hold one.
#[cfg(test)]
pub(crate) fn unlinked(cx: &mut gpui::App) -> gpui::Entity<Link> {
    cx.new(|_| Link::empty(None, None))
}

/// A link bound to an explicit test `Launcher`, exercising the owned
/// readiness-pipe `find_or_start` -> `Net::open` -> `Link::connected` path
/// across platforms without consulting `current_exe()`.
#[cfg(test)]
pub(crate) fn with_launcher(launcher: Arc<Launcher>, cx: &mut gpui::App) -> gpui::Entity<Link> {
    cx.new(|cx| {
        let mut link = Link::empty(Some(launcher), None);
        link.look(cx);
        link
    })
}

/// The link, made once for the app.
pub(crate) fn new(data_dir: Option<&Path>, cx: &mut gpui::App) -> gpui::Entity<Link> {
    cx.new(|cx| Link::new(data_dir, cx))
}

#[cfg(all(test, unix))]
mod launch_tests {
    use super::*;

    #[test]
    fn quit_stops_a_pending_child_and_prevents_a_later_spawn() -> gpui::Result<()> {
        let mut pending = Pending::default();
        pending.start(|| std::process::Command::new("sleep").arg("60").spawn())?;
        let pid = pending
            .child
            .as_ref()
            .ok_or_else(|| std::io::Error::other("child missing"))?
            .id();
        pending.quit();
        assert!(
            !std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .output()?
                .status
                .success()
        );
        let mut spawned = false;
        assert!(
            pending
                .start(|| {
                    spawned = true;
                    Err(std::io::ErrorKind::Interrupted.into())
                })
                .is_err()
        );
        assert!(!spawned);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chooser that a listener has open sends many in a row, and no page here shows
    /// what they are about.
    #[test]
    fn events_of_lookups_alone_are_passed_over() {
        use LibraryChange::{Artwork, ArtworkOffers, Credits, Identification};
        let is_passed_over = |changed: &[LibraryChange]| {
            let event = ritornel_contract::LibraryEvent {
                library_revision: 1,
                catalog_revision: 1,
                changed: changed.to_vec(),
            };
            is_of_lookups_alone(&Event::Library(event))
        };
        assert!(is_passed_over(&[ArtworkOffers]));
        assert!(is_passed_over(&[Identification, Credits, ArtworkOffers]));
        assert!(!is_passed_over(&[ArtworkOffers, Artwork]));
        assert!(!is_passed_over(&[]));
    }

    #[gpui::test]
    fn quit_keeps_dispatching_until_owned_server_exits(cx: &mut gpui::TestAppContext) {
        use crate::server_tests::{must, server_program, wait_until};
        use std::sync::mpsc;

        cx.executor().allow_parking();
        let scratch = must(tempfile::tempdir(), "temporary data directory");
        let program = must(server_program(), "test server binary");
        let launcher = Arc::new(Launcher::new(scratch.path().to_owned(), Some(program)));
        let server = must(rt().block_on(launcher.find_or_start()), "launch server");
        let link = Link::empty(Some(launcher.clone()), None);
        let stop = link.stop_started();
        let (held, acquired) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let quitting = link.quitting.clone();
        let pending = link.pending;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                // Hold the same lock as a launch in progress. Only the UI can release
                // it, so doing cleanup on the UI thread deterministically fails.
                let _guard = pending.lock().unwrap_or_else(PoisonError::into_inner);
                assert!(held.send(()).is_ok());
                must(
                    released.recv_timeout(Duration::from_secs(60)),
                    "UI did not release the launch lock",
                );
            });
            must(acquired.recv(), "launch lock acquired");
            cx.update(|cx| {
                crate::install_quit(stop.clone(), quitting, cx);
                cx.dispatch_action(&crate::frame::Quit);
            });
            cx.run_until_parked();
            cx.update(|cx| cx.dispatch_action(&crate::frame::Quit));
            cx.run_until_parked();
            assert!(stop.peek().is_none());
            assert_eq!(launcher.owned_pid(), Some(server.pid()));
            must(release.send(()), "release launch lock");
        });
        wait_until(cx, "Quit completed server shutdown", |_| {
            stop.peek().is_some()
        });
        assert!(!scratch.path().join("server.json").exists());
        assert!(launcher.owned_pid().is_none());
        assert!(rt().block_on(launcher.find_or_start()).is_err());
    }

    #[test]
    fn the_title_bar_is_working_while_it_connects_and_failed_with_no_server() {
        let away = |why| State::Away {
            why,
            message: None,
            data_dir: None,
        };
        let working = ("Connecting…", Status::Working);
        let failed = ("Not connected", Status::Fail);
        assert_eq!(unconnected(None, &State::Looking, true), working);
        assert_eq!(unconnected(None, &away(Why::Starting), false), working);
        assert_eq!(unconnected(None, &away(Why::Lost), true), working);
        for why in [
            Why::NotRunning,
            Why::Unreachable,
            Why::Incompatible,
            Why::Failed,
        ] {
            // Failed, then asked to look again: working while it looks,
            // and failed again if it finds none.
            assert_eq!(unconnected(None, &away(why), false), failed, "{why:?}");
            assert_eq!(unconnected(None, &away(why), true), working, "{why:?}");
        }
        // Preparing the library, or saving a copy of it first, is working
        // whatever else is so.
        for step in [
            ritornel_contract::local::Preparing::Backup,
            ritornel_contract::local::Preparing::Migration,
            ritornel_contract::local::Preparing::History,
        ] {
            let status = PreparingStatus {
                step,
                phase: step.into(),
                done: None,
                total: None,
            };
            assert_eq!(
                unconnected(Some(&status), &away(Why::Failed), false),
                ("Updating your library…", Status::Working)
            );
        }
    }

    mod event_stream_recovery {
        use std::cell::Cell;
        use std::rc::Rc;

        use ritornel_client::Client;
        use ritornel_contract::{EVENT_METHOD, Frame, Notification, ServerRole};
        use tokio::sync::mpsc;

        use super::*;

        fn server_event_frame(revision: u64) -> String {
            Frame::Notification(Notification {
                method: EVENT_METHOD.to_owned(),
                params: Some(json!({
                    "topic": "servers",
                    "server": {
                        "serverId": "server_00000000000070008000000000000001",
                        "name": "Hub",
                        "role": "hub",
                        "isThisServer": false,
                        "reachable": true,
                        "sinceAtMs": null,
                        "contractVersion": 14,
                        "minContractVersion": 14,
                        "capabilities": [],
                        "revision": revision,
                    }
                })),
            })
            .encode()
        }

        fn wait_for(
            cx: &mut gpui::TestAppContext,
            mut check: impl FnMut(&mut gpui::TestAppContext) -> bool,
        ) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                cx.run_until_parked();
                if check(cx) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for link state"
                );
                std::thread::yield_now();
            }
        }

        #[gpui::test]
        fn quit_advice_uses_the_connected_servers_ownership(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let link = cx.update(unlinked);
            for stops_on_quit in [true, false] {
                let (net, events, peer) = rt().block_on(async {
                    let (send, _calls) = mpsc::channel(1);
                    let (peer, receive) = mpsc::channel(1);
                    let mut client = Client::over_memory(send, receive);
                    let events = client.take_events();
                    (
                        Arc::new(Net::test_session(Arc::new(client), ServerRole::Hub)),
                        events,
                        peer,
                    )
                });
                link.update(cx, |link, cx| {
                    link.connected(net, events, stops_on_quit, cx)
                });
                assert_eq!(
                    link.read_with(cx, |link, _| link.quitting_stops_the_server()),
                    stops_on_quit
                );
                drop(peer);
                wait_for(cx, |cx| link.read_with(cx, |link, _| link.net().is_none()));
                assert!(!link.read_with(cx, |link, _| link.quitting_stops_the_server()));
            }
        }

        #[gpui::test]
        fn quit_suppresses_disconnect_recovery(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let link = cx.update(unlinked);
            let (net, events, peer) = rt().block_on(async {
                let (send, _calls) = mpsc::channel(1);
                let (peer, receive) = mpsc::channel(1);
                let mut client = Client::over_memory(send, receive);
                let events = client.take_events();
                (
                    Arc::new(Net::test_session(Arc::new(client), ServerRole::Hub)),
                    events,
                    peer,
                )
            });
            let mut reader = link.update(cx, |link, cx| {
                link.connect(net, events, cx);
                link.attempt.take()
            });
            cx.update(|cx| {
                let link = link.read(cx);
                crate::install_quit(link.stop_started(), link.quitting.clone(), cx);
                cx.dispatch_action(&crate::frame::Quit);
            });
            drop(peer);
            // Wait for the event reader to process EOF before inspecting the link.
            wait_for(cx, |_| {
                reader
                    .as_mut()
                    .is_some_and(|task| task.now_or_never().is_some())
            });
            link.read_with(cx, |link, _| {
                assert!(link.quitting.get());
                assert!(matches!(link.state, State::Connected(_)));
                assert!(!link.looking);
                assert!(link.attempt.is_none());
            });
        }

        #[gpui::test]
        fn lag_transitions_link_to_away_and_reconnects(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let (net, events, to_client) = rt().block_on(async {
                let (to_server, _from_client) = mpsc::channel::<String>(16);
                let (to_client, from_server) = mpsc::channel::<String>(2048);
                let mut client = Client::over_memory(to_server, from_server);
                let events = client.take_events();
                let net = Arc::new(Net::test_session(Arc::new(client), ServerRole::Hub));
                (net, events, to_client)
            });

            let received = Rc::new(Cell::new(0usize));
            let received_flag = Rc::clone(&received);
            let away_count = Rc::new(Cell::new(0usize));
            let away_flag = Rc::clone(&away_count);
            let link = cx.update(unlinked);
            let _sub = cx.update(|cx| {
                cx.subscribe(&link, move |_, event, _| match event {
                    LinkEvent::Server(_) => received_flag.set(received_flag.get() + 1),
                    LinkEvent::Away => away_flag.set(away_flag.get() + 1),
                    _ => {}
                })
            });

            // Connect first and verify steady-state event delivery before stalling.
            link.update(cx, |link, cx| link.connect(net, events, cx));
            rt().block_on(async {
                assert!(to_client.send(server_event_frame(1)).await.is_ok());
            });
            wait_for(cx, |_| received.get() == 1);

            // Stall the GPUI foreground while Tokio receives more than the ring's
            // capacity, then resume foreground polling to observe lag recovery.
            rt().block_on(async {
                for revision in 2..=1101 {
                    assert!(to_client.send(server_event_frame(revision)).await.is_ok());
                }
                while to_client.capacity() < to_client.max_capacity() {
                    tokio::task::yield_now().await;
                }
            });

            // On `unlinked` (no launcher), disconnect emits `Away` once and
            // `link.look(cx)` immediately emits `Away` a second time with
            // `Why::Failed`, proving both the disconnect and reconnect dispatch ran.
            wait_for(cx, |cx| {
                away_count.get() >= 2
                    && link.read_with(cx, |link, _| {
                        link.net().is_none()
                            && matches!(
                                link.state,
                                State::Away {
                                    why: Why::Failed,
                                    ..
                                }
                            )
                    })
            });
            drop(to_client);
        }

        #[gpui::test]
        fn malformed_event_keeps_session_connected(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let (net, events, to_client) = rt().block_on(async {
                let (to_server, _from_client) = mpsc::channel::<String>(16);
                let (to_client, from_server) = mpsc::channel::<String>(16);
                let mut client = Client::over_memory(to_server, from_server);
                let events = client.take_events();
                let net = Arc::new(Net::test_session(Arc::new(client), ServerRole::Hub));
                (net, events, to_client)
            });

            let received = Rc::new(Cell::new(0usize));
            let received_flag = Rc::clone(&received);
            let away_seen = Rc::new(Cell::new(false));
            let away_flag = Rc::clone(&away_seen);
            let link = cx.update(unlinked);
            let _sub = cx.update(|cx| {
                cx.subscribe(&link, move |_, event, _| match event {
                    LinkEvent::Server(_) => received_flag.set(received_flag.get() + 1),
                    LinkEvent::Away => away_flag.set(true),
                    _ => {}
                })
            });

            link.update(cx, |link, cx| link.connect(net, events, cx));
            rt().block_on(async {
                let bad = Frame::Notification(Notification {
                    method: EVENT_METHOD.to_owned(),
                    params: Some(json!({ "topic": "playback", "state": "bogus" })),
                })
                .encode();
                assert!(to_client.send(bad).await.is_ok());
                assert!(to_client.send(server_event_frame(2)).await.is_ok());
            });

            wait_for(cx, |_| received.get() == 1);
            assert!(!away_seen.get());
            assert!(link.read_with(cx, |link, _| link.net().is_some()));
        }

        /// Everyone else would read again for nothing.
        #[gpui::test]
        fn credits_alone_are_told_apart_from_the_rest(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let (net, events, to_client) = rt().block_on(async {
                let (to_server, _from_client) = mpsc::channel::<String>(16);
                let (to_client, from_server) = mpsc::channel::<String>(16);
                let mut client = Client::over_memory(to_server, from_server);
                let events = client.take_events();
                let net = Arc::new(Net::test_session(Arc::new(client), ServerRole::Hub));
                (net, events, to_client)
            });
            let heard = Rc::new(std::cell::RefCell::new(Vec::new()));
            let hears = Rc::clone(&heard);
            let credits = Rc::new(std::cell::RefCell::new(Vec::new()));
            let counts = Rc::clone(&credits);
            let link = cx.update(unlinked);
            let _sub = cx.update(|cx| {
                cx.subscribe(&link, move |_, event, _| {
                    if let LinkEvent::Server(Event::Library(event)) = event {
                        let said = (event.library_revision, event.changed.clone());
                        hears.borrow_mut().push(said);
                    }
                })
            });
            let _credited = cx.update(|cx| {
                cx.subscribe(&link, move |_, hint: &CreditsChanged, _| {
                    counts.borrow_mut().push(hint.identification)
                })
            });
            let offers = Rc::new(Cell::new(0));
            let offered = Rc::clone(&offers);
            let _offered = cx.update(|cx| {
                cx.subscribe(&link, move |_, _: &OffersChanged, _| {
                    offered.set(offered.get() + 1)
                })
            });
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let changes = [
                json!(["identification"]),
                json!(["metadata", "identification"]),
                json!(["credits"]),
                json!(["identification", "credits"]),
                json!(["stats", "credits"]),
                json!(["membership"]),
                json!(["credits", "artwork_offers"]),
                json!(["artwork_offers"]),
                json!(["identification", "artwork_offers"]),
                json!([]),
            ];
            rt().block_on(async {
                for (revision, changed) in (1..).zip(changes) {
                    let frame = Frame::Notification(Notification {
                        method: EVENT_METHOD.to_owned(),
                        params: Some(json!({ "topic": "library", "libraryRevision": revision,
                            "catalogRevision": 1, "changed": changed })),
                    });
                    assert!(to_client.send(frame.encode()).await.is_ok());
                }
            });
            wait_for(cx, |_| {
                heard.borrow().last().is_some_and(|last| last.0 == 10)
            });
            let expected = [
                (
                    2,
                    vec![LibraryChange::Metadata, LibraryChange::Identification],
                ),
                (5, vec![LibraryChange::Stats, LibraryChange::Credits]),
                (6, vec![LibraryChange::Membership]),
                (10, vec![]),
            ];
            assert_eq!(*heard.borrow(), expected);
            assert_eq!(*credits.borrow(), [Some(1), None, Some(4), None, Some(9)]);
            assert_eq!(offers.get(), 3);
        }
    }
}

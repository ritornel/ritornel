//! The system's media session: Now Playing and the media keys, held by the
//! server process so they work with no window open. See "OS integration" in
//! docs/internals/playback.md.
//!
//! A thread of its own owns the system's controls and shows a player's
//! state: this server's own, or another one it follows
//! (`dispatch::media_target`). A second thread passes each key on to that
//! player by the path a contract call takes, so that a player slow to
//! answer holds up nothing shown. The system's own controls are
//! `platform::MediaControls`:
//!
//! - macOS: souvlaki's Now Playing. The main thread blocks in the run loop,
//!   which is all macOS needs to deliver the keys (`platform::wait`).
//! - Linux: MPRIS on the session bus, served from the server's own async
//!   runtime. A server with no session bus has none, quietly.
//! - Windows: the system's media transport controls (`ritornel-windows`),
//!   tied to the hidden window `serve` opens there.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ritornel_contract::{PlaybackState, PlaybackStatus};
use ritornel_engine::Id;
use ritornel_playback::{NowPlaying, PlayerState, Status, TrackDisplay};
use tokio::runtime::Handle;
use tracing::{debug, warn};

use crate::dispatch::{Core, lock};
use crate::platform::MediaControls;

/// How long a key waits for the ones before it. One that has waited longer
/// is dropped: a player that could not be reached does not carry out, once
/// it can be, every key pressed meanwhile.
const KEY_WAIT: Duration = Duration::from_secs(5);

/// How long a satellite waits for its hub to send a cover.
const COVER_WAIT: Duration = Duration::from_secs(10);

/// The system's controls, as the thread drives them. Dropping them takes
/// the player off the system's Now Playing and lets its keys go.
pub(crate) trait Controls {
    /// Shows the track the player is on, with its cover.
    fn set_track(&mut self, state: &PlayerState, cover: Option<&Path>);

    /// Shows the status and the position.
    fn set_state(&mut self, state: &PlayerState);
}

impl Controls for MediaControls {
    fn set_track(&mut self, state: &PlayerState, cover: Option<&Path>) {
        Self::set_track(self, state, cover);
    }

    fn set_state(&mut self, state: &PlayerState) {
        Self::set_state(self, state);
    }
}

/// What a media key asks of the player.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code, reason = "each system's controls send only some keys")]
pub(crate) enum Key {
    Toggle,
    Play,
    Pause,
    Next,
    /// To the entry after this one only: nothing if the player has moved
    /// on from it. Only MPRIS names the entry.
    NextFrom(Id),
    Previous,
    /// To this position, in milliseconds, in whichever entry the player is
    /// on. MPRIS's seeks name the entry; macOS's and Windows' do not.
    Seek(u64),
    /// To this position, in milliseconds, in this entry only: nothing if
    /// the player has moved on from it. Only MPRIS names the entry.
    SeekIn {
        entry: Id,
        position_ms: u64,
    },
    /// The player's own volume, 0 to 1. Only MPRIS sets it.
    Volume(f64),
}

/// Where the system's controls send each key: back to the session's
/// thread, which carries it out.
pub(crate) type Keys = Arc<dyn Fn(Key) + Send + Sync>;

enum Message {
    /// The state of this server's own player (`None` clears local state).
    Own(Option<Box<PlayerState>>),
    /// The state of the player followed: `None` while it cannot be reached.
    Followed(Option<Box<PlayerState>>),
    /// No other player is followed any more.
    ShowOwn,
    /// The hub sent this cover.
    Cover(Id),
    Stop,
}

/// The session's threads. Dropping it, or [`stop`](Self::stop), stops them.
#[derive(Debug)]
pub(crate) struct MediaSession {
    send: Sender<Message>,
    key_stop: Sender<Option<(Instant, Key)>>,
    /// Set as the session stops, so that the session thread does not work
    /// through what is queued before the stop, opening the controls again.
    stopping: Arc<AtomicBool>,
    /// Set as the key worker stops (including on macOS where the session
    /// thread stays tied to the main run loop), so no further key presses
    /// dispatch playback commands during shutdown.
    keys_stopping: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
    keys_thread: Mutex<Option<JoinHandle<()>>>,
}

impl MediaSession {
    /// Starts the session for `core`, with `runtime` for a platform that
    /// serves the session from it. Nothing is shown to the system until
    /// the player first plays, so a server restored paused leaves the keys
    /// with whatever played last, as macOS does for every player.
    pub(crate) fn start(core: Weak<Core>, runtime: Handle) -> std::io::Result<Self> {
        Self::start_on(core, runtime, MediaControls::open)
    }

    /// Starts the session on the controls `open` gives.
    pub(crate) fn start_on<C: Controls>(
        core: Weak<Core>,
        runtime: Handle,
        open: impl Fn(Keys, &Handle) -> Option<C> + Send + 'static,
    ) -> std::io::Result<Self> {
        let (send, receive) = mpsc::channel();
        let (press, pressed) = mpsc::channel::<Option<(Instant, Key)>>();
        let key_stop = press.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let keys_stopping = Arc::new(AtomicBool::new(false));
        let keys: Keys = Arc::new(move |key| {
            let _ = press.send(Some((Instant::now(), key)));
        });
        let keys_thread = std::thread::Builder::new()
            .name("ritornel-media-keys".to_owned())
            .spawn({
                let (core, keys_stopping) = (core.clone(), Arc::clone(&keys_stopping));
                move || carry_out(&core, &pressed, &keys_stopping)
            })?;
        let thread = std::thread::Builder::new()
            .name("ritornel-media-session".to_owned())
            .spawn({
                let (core, runtime) = (core.clone(), runtime.clone());
                let (covers, stopping) = (send.clone(), Arc::clone(&stopping));
                move || {
                    let shows = Shows {
                        core,
                        runtime,
                        open: |runtime: &Handle| open(Arc::clone(&keys), runtime),
                        covers,
                        controls: None,
                        shown: None,
                        own: None,
                        followed: None,
                    };
                    shows.run(&receive, &stopping);
                }
            })?;
        Ok(Self {
            send,
            key_stop,
            stopping,
            keys_stopping,
            thread: Mutex::new(Some(thread)),
            keys_thread: Mutex::new(Some(keys_thread)),
        })
    }

    /// Shows or clears the state of this server's own player, unless another is
    /// followed.
    pub(crate) fn show(&self, state: Option<&PlayerState>) {
        self.send(Message::Own(state.map(|s| Box::new(s.clone()))));
    }

    /// Shows the state of the player followed, or nothing while it cannot
    /// be reached.
    pub(crate) fn show_followed(&self, state: Option<PlaybackState>) {
        let state = state.map(|state| Box::new(player_state(state)));
        self.send(Message::Followed(state));
    }

    /// Shows this server's own player again.
    pub(crate) fn show_own(&self) {
        self.send(Message::ShowOwn);
    }

    fn send(&self, message: Message) {
        let _ = self.send.send(message);
    }

    /// Stops and joins the media-key worker thread without stopping the
    /// platform session thread, so no further OS key presses can dispatch
    /// playback commands during shutdown.
    pub(crate) fn stop_keys(&self) {
        self.keys_stopping.store(true, Ordering::Release);
        let _ = self.key_stop.send(None);
        let keys_thread = lock(&self.keys_thread).take();
        if let Some(keys_thread) = keys_thread {
            let _ = keys_thread.join();
        }
    }

    /// Stops both threads and waits for them, which takes the player off the
    /// session bus and drains any in-flight media-key command. The server
    /// does this while its runtime still runs, where the session is served
    /// from it (`Server::stop`). Each wait on the session bus is bounded; the
    /// key-worker join waits for any already-started key command to finish
    /// (with local audio opens cancelled ahead of joining).
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.keys_stopping.store(true, Ordering::Release);
        let _ = self.key_stop.send(None);
        self.send(Message::Stop);
        let thread = lock(&self.thread).take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        self.stop_keys();
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.keys_stopping.store(true, Ordering::Release);
        let _ = self.key_stop.send(None);
        self.send(Message::Stop);
    }
}

/// Carries out each key in turn, until shutdown or the controls drop.
fn carry_out(core: &Weak<Core>, pressed: &Receiver<Option<(Instant, Key)>>, stopping: &AtomicBool) {
    while let Ok(Some((at, key))) = pressed.recv() {
        let Some(core) = core.upgrade() else { return };
        if stopping.load(Ordering::Acquire) {
            return;
        }
        debug!(?key, "a media key");
        if at.elapsed() > KEY_WAIT {
            warn!(?key, "a media key waited too long to be carried out");
        } else {
            core.media_key(key);
        }
    }
}

/// A state, and when it was sent: one that plays has moved on since.
struct Held {
    state: PlayerState,
    at: Instant,
}

impl Held {
    fn new(state: Box<PlayerState>) -> Self {
        Self {
            state: *state,
            at: Instant::now(),
        }
    }

    /// The state as it is by now.
    fn now(&self) -> PlayerState {
        let mut state = self.state.clone();
        if state.status == Status::Playing {
            let since = i64::try_from(self.at.elapsed().as_millis()).unwrap_or(i64::MAX);
            let at = state.position_ms.saturating_add(since);
            state.position_ms = state.duration_ms.map_or(at, |end| at.min(end));
        }
        state
    }
}

/// What the metadata was last sent for. A player just moved to may name its
/// track, its cover and its length only once it has read them.
#[derive(PartialEq)]
struct Showing {
    entry: Id,
    /// The appearance and its title.
    track: Option<(Id, Option<String>)>,
    art: Option<Id>,
    duration_ms: Option<i64>,
}

impl Showing {
    fn of(state: &PlayerState) -> Option<Self> {
        let now = state.current.as_ref()?;
        Some(Self {
            entry: now.entry_id,
            track: now
                .track
                .as_ref()
                .map(|track| (track.appearance, track.title.clone())),
            art: art_of(state),
            duration_ms: state.duration_ms,
        })
    }
}

/// What the session's thread holds.
struct Shows<C, O> {
    core: Weak<Core>,
    runtime: Handle,
    open: O,
    covers: Sender<Message>,
    controls: Option<C>,
    /// What is shown, so the metadata is sent once a track.
    shown: Option<Showing>,
    /// This server's own player, once it has first played.
    own: Option<Held>,
    /// The player followed, if one is and it has been asked, and its state
    /// while it can be reached.
    followed: Option<Option<Held>>,
}

impl<C: Controls, O: Fn(&Handle) -> Option<C>> Shows<C, O> {
    fn run(mut self, receive: &Receiver<Message>, stopping: &AtomicBool) {
        while let Ok(first) = receive.recv() {
            let mut next = Some(first);
            // All that waits is taken before anything is shown: what is
            // overtaken already is not.
            while let Some(message) = next {
                if stopping.load(Ordering::Acquire) || matches!(message, Message::Stop) {
                    return;
                }
                self.take(message);
                next = receive.try_recv().ok();
            }
            self.show();
        }
    }

    fn take(&mut self, message: Message) {
        match message {
            Message::Own(Some(state)) => {
                if self.own.is_some() || state.status.wants_sound() {
                    self.own = Some(Held::new(state));
                }
            }
            Message::Own(None) => self.own = None,
            Message::Followed(state) => self.followed = Some(state.map(Held::new)),
            Message::ShowOwn => self.followed = None,
            Message::Cover(art) => {
                let shows = self.state().and_then(|state| art_of(&state));
                if shows == Some(art) {
                    // Its metadata is sent again, with the cover.
                    self.shown = None;
                }
            }
            Message::Stop => {}
        }
    }

    /// The state to show. A player followed is shown while it plays or is
    /// paused, and this server's own from when it first plays.
    fn state(&self) -> Option<PlayerState> {
        let held = match &self.followed {
            Some(followed) => followed
                .as_ref()
                .filter(|held| held.state.status != Status::Stopped),
            None => self.own.as_ref(),
        };
        held.map(Held::now)
    }

    /// Shows the state: the track when it has changed, and always the
    /// status with the position, from which macOS decides who has the keys.
    fn show(&mut self) {
        let Some(state) = self.state() else {
            self.controls = None;
            self.shown = None;
            return;
        };
        if self.controls.is_none() {
            self.controls = (self.open)(&self.runtime);
        }
        let Some(controls) = &mut self.controls else {
            return;
        };
        let now = state.current.as_ref();
        let showing = Showing::of(&state);
        if showing != self.shown {
            self.shown = showing;
            let core = self.core.upgrade();
            let track = now.and_then(|now| now.track.as_ref());
            let cover = core
                .as_ref()
                .zip(track)
                .and_then(|(core, track)| core.now_playing_cover(track));
            controls.set_track(&state, cover.as_deref());
            if let (None, Some(core), Some(art)) = (cover, core, art_of(&state)) {
                fetch_cover(&core, art, &self.runtime, self.covers.clone());
            }
        }
        controls.set_state(&state);
    }
}

fn art_of(state: &PlayerState) -> Option<Id> {
    state.current.as_ref()?.track.as_ref()?.art
}

/// On a satellite, asks the hub for a cover and says when it is there. A
/// hub that is away leaves the track without one.
fn fetch_cover(core: &Arc<Core>, art: Id, runtime: &Handle, covers: Sender<Message>) {
    let Some(uplink) = core.uplink() else { return };
    let core = Arc::downgrade(core);
    runtime.spawn(async move {
        let Some(core) = core.upgrade() else { return };
        let fetched = core.now_playing_cover_from_hub(&uplink, art);
        match tokio::time::timeout(COVER_WAIT, fetched).await {
            Ok(true) => {
                let _ = covers.send(Message::Cover(art));
            }
            Ok(false) | Err(_) => debug!(%art, "the hub sent no cover for Now Playing"),
        }
    });
}

/// What another player says of itself, as this server's own is shown.
fn player_state(state: PlaybackState) -> PlayerState {
    let signed = |ms: u64| i64::try_from(ms).unwrap_or(i64::MAX);
    let track = state.track.map(|track| {
        let mut shown = TrackDisplay::new(track.track_id.into());
        shown.title = track.title;
        shown.artist = track.artist;
        shown.album = track.album;
        shown.art = track.image_id.map(Into::into);
        shown
    });
    PlayerState {
        revision: state.revision,
        status: match state.status {
            PlaybackStatus::Stopped => Status::Stopped,
            PlaybackStatus::Playing => Status::Playing,
            PlaybackStatus::Paused => Status::Paused,
            PlaybackStatus::Buffering => Status::Buffering,
        },
        current: state.entry_id.map(|entry_id| NowPlaying {
            entry_id: entry_id.into(),
            index: state.index.map_or(0, |index| index as usize),
            track,
            format: None,
        }),
        position_ms: signed(state.position_ms),
        duration_ms: state.duration_ms.map(signed),
        queue_revision: signed(state.queue_revision),
        queue_length: usize::try_from(state.queue_length).unwrap_or(usize::MAX),
        shuffle: state.shuffle,
        repeat: crate::dispatch::repeat_of(state.repeat),
        output: Default::default(),
        output_mode: state.output.mode,
        output_failing: None,
        volume: state.volume,
        muted: state.muted,
        // A seek is told from the position alone.
        seeks: 0,
    }
}

/// A file URL for a path, escaped: the data directory has a space in it.
/// Now Playing and MPRIS take a cover by its URL.
#[allow(dead_code, reason = "Windows' controls take a cover by its path")]
pub(crate) fn file_url(path: &Path) -> String {
    let mut url = "file://".to_owned();
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[derive(Default)]
    struct StubScreen {
        opened: AtomicUsize,
        closed: AtomicUsize,
        title: Mutex<Option<String>>,
        status: Mutex<Option<Status>>,
        position_ms: Mutex<i64>,
    }

    struct StubControls(Arc<StubScreen>);

    impl Controls for StubControls {
        fn set_track(&mut self, state: &PlayerState, _cover: Option<&Path>) {
            *lock(&self.0.title) = state
                .current
                .as_ref()
                .and_then(|now| now.track.as_ref())
                .and_then(|track| track.title.clone());
        }

        fn set_state(&mut self, state: &PlayerState) {
            *lock(&self.0.status) = Some(state.status);
            *lock(&self.0.position_ms) = state.position_ms;
        }
    }

    impl Drop for StubControls {
        fn drop(&mut self) {
            self.0.closed.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn test_state(title: &str, status: Status, position_ms: i64) -> PlayerState {
        let mut track = TrackDisplay::new(Id::from_bytes([2; 16]));
        track.title = Some(title.to_owned());
        PlayerState {
            revision: 1,
            status,
            current: Some(NowPlaying {
                entry_id: Id::from_bytes([1; 16]),
                index: 0,
                track: Some(track),
                format: None,
            }),
            position_ms,
            duration_ms: Some(120_000),
            queue_revision: 1,
            queue_length: 1,
            shuffle: false,
            repeat: ritornel_playback::Repeat::Off,
            output: Default::default(),
            output_mode: ritornel_contract::OutputMode::Shared,
            output_failing: None,
            volume: 1.0,
            muted: false,
            seeks: 0,
        }
    }

    #[tokio::test]
    async fn shows_own_none_preserves_followed_then_closes_on_show_own() {
        let screen = Arc::new(StubScreen::default());
        let (covers, _rx) = mpsc::channel();
        let mut shows = Shows {
            core: Weak::new(),
            runtime: Handle::current(),
            open: {
                let screen = Arc::clone(&screen);
                move |_: &Handle| {
                    screen.opened.fetch_add(1, Ordering::Relaxed);
                    Some(StubControls(Arc::clone(&screen)))
                }
            },
            covers,
            controls: None,
            shown: None,
            own: None,
            followed: None,
        };

        shows.take(Message::Own(Some(Box::new(test_state(
            "Local Song",
            Status::Playing,
            100,
        )))));
        shows.show();
        assert_eq!(screen.opened.load(Ordering::Relaxed), 1);
        assert_eq!(screen.closed.load(Ordering::Relaxed), 0);
        assert_eq!(lock(&screen.title).as_deref(), Some("Local Song"));

        shows.take(Message::Followed(Some(Box::new(test_state(
            "Remote Song",
            Status::Paused,
            500,
        )))));
        shows.show();
        assert_eq!(screen.opened.load(Ordering::Relaxed), 1);
        assert_eq!(screen.closed.load(Ordering::Relaxed), 0);
        assert_eq!(lock(&screen.title).as_deref(), Some("Remote Song"));
        assert_eq!(*lock(&screen.status), Some(Status::Paused));
        assert_eq!(*lock(&screen.position_ms), 500);

        // Clearing local state must keep the paused followed session open and selected.
        shows.take(Message::Own(None));
        shows.show();
        assert_eq!(screen.opened.load(Ordering::Relaxed), 1);
        assert_eq!(screen.closed.load(Ordering::Relaxed), 0);
        let kept = shows.state().expect("followed state remains active");
        assert_eq!(kept.status, Status::Paused);
        assert_eq!(kept.position_ms, 500);

        // Returning to local must close the controls because `own` was cleared.
        shows.take(Message::ShowOwn);
        shows.show();
        assert!(shows.state().is_none());
        assert_eq!(screen.opened.load(Ordering::Relaxed), 1);
        assert_eq!(screen.closed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_cover_path_is_escaped_into_a_file_url() {
        let url = file_url(Path::new(
            "/Users/a/Library/Application Support/Ritornel/cache/x-512.jpg",
        ));
        assert_eq!(
            url,
            "file:///Users/a/Library/Application%20Support/Ritornel/cache/x-512.jpg"
        );
    }

    #[test]
    fn stop_joins_media_key_worker_before_returning() {
        struct NotifyControls(Sender<()>);
        impl Controls for NotifyControls {
            fn set_track(&mut self, _: &PlayerState, _: Option<&Path>) {}
            fn set_state(&mut self, _: &PlayerState) {
                let _ = self.0.send(());
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, _scratch) = crate::testing::core();
        let (keys_tx, keys_rx) = mpsc::channel();
        let (shown_tx, shown_rx) = mpsc::channel();
        let session = MediaSession::start_on(Arc::downgrade(&core), rt.handle().clone(), {
            move |keys: Keys, _: &Handle| {
                let _ = keys_tx.send(keys);
                Some(NotifyControls(shown_tx.clone()))
            }
        })
        .unwrap();
        // Wait until `ritornel-media-session` finishes showing the state so it
        // exits immediately on `stop()`, isolating `ritornel-media-keys`.
        session.show(Some(&test_state("Song", Status::Playing, 0)));
        let keys = keys_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("media session did not open controls");
        shown_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("media session did not finish showing initial state");
        // Stall `core.stores` so `core.media_key` enters in-flight and blocks on its RPC.
        let stall = core.stall();
        keys(Key::Pause);
        let wait_core = Arc::clone(&core);
        let entered = rt.block_on(async move {
            tokio::time::timeout(Duration::from_secs(5), async move {
                let mut rx = wait_core.in_flight_rx();
                let _ = rx.wait_for(|&c| c > 0).await;
            })
            .await
        });
        assert!(entered.is_ok(), "media-key worker did not enter media_key");

        let session = Arc::new(session);
        let (stopped_tx, stopped_rx) = mpsc::channel();
        let stop_session = Arc::clone(&session);
        let stopper = std::thread::spawn(move || {
            stop_session.stop();
            let _ = stopped_tx.send(());
        });
        assert!(
            stopped_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "MediaSession::stop returned while ritornel-media-keys was still in flight"
        );
        drop(stall);
        stopped_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("MediaSession::stop did not finish after media-key worker unblocked");
        stopper.join().unwrap();
    }
}

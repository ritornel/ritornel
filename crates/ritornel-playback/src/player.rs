//! The player: one queue, one session and one listen recorder above a
//! renderer. See "Queue and session" and "Recording a listen" in
//! docs/internals/playback.md.
//!
//! This is the control side, and it owns all state. It does nothing on its
//! own: a command changes it, and a tick, which the server gives it a few
//! times a second, takes in what the output did, saves the listens when a
//! save is due, and moves on when a track's audio runs out. A test drives
//! both with a fake renderer and clocks it sets.
//!
//! Every command and every tick first takes in what the output said, so
//! nothing is decided on a track the output has left: one that ran into
//! the next has made the next current by then. Each span handed down is
//! registered with the listen it opens or carries on, as it is decided, and
//! the listens are folded from the output's events alone ([`Recorder`]).
//! Saving them is a step of its own, and one that fails only puts off the
//! next: what the player did is still said, and why saving fails is read
//! with [`Player::save_failing`].
//!
//! An output that cannot be opened, or that goes away, is no track's
//! fault: the player waits, paused where it is, and says why in its state
//! until play opens the output again.
//!
//! A device the renderer drives can be paused, played on and turned up at
//! the device. The player follows it (`Player::mirror`), and the listen
//! carries on as across a pause of its own.
//!
//! An output the player has wanted no sound from for a while, or that has
//! gone stale while paused, is closed: a paused track is let go with it,
//! its listen held open, and play loads it again where it was.
//!
//! The entry that follows is prepared as soon as a track starts, and again
//! whenever an edit lets it go, and the renderer joins it with no gap. An
//! entry queued from an album plays at its album's ReplayGain, any other at
//! its track's. The volume is the player's own.
//!
//! The queue keeps its two orders in [`Queue`]; what edits it is in
//! `edits`. Shuffle is a stored play order, and repeat is off, all or one;
//! [`Player::following`] is where both decide what comes next.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ritornel_contract::{OutputMode, OutputProblemReason, Platform};
use ritornel_domain::history::{ContextKind, CopyKind, EndReason, StartReason};

use crate::arriving::Arriving;
use crate::catalog::{Catalog, Copy, TrackDisplay};
use crate::listen::{Recorder, Span};
use crate::move_store::{forget_player_takes, save_handoff_pause};
use crate::queue::{Queue, Random, Repeat};
use crate::renderer::{
    End, Event, FileFacts, Format, OpenCancel, OutputRuntime, Played, Progress, RenderError,
    Renderer, ReplayGain, TrackMeta, VolumeAsked, mime_of,
};
use crate::store::{
    Change, Entry, Started, Wrote, clear_failed, close_crashed_listens_of, leave_listener,
    mark_failed, playback_session, queue, record_command, save_listens, save_player_place,
    set_listener,
};
use crate::timekeeping::Timekeeper;
use crate::{Clock, Entropy, Error, Id, ServerStore, new_id};
use ritornel_store::Command;
use ritornel_store::history_record::{CaptureHardwareKind, CapturePlayedVia};

mod edits;
mod handoff;

pub use edits::{AddTracks, Order, Place, QueuePage, Settings};

/// How often an open listen is saved while it plays: every this much
/// heard.
pub const CHECKPOINT_EVERY_MS: i64 = 5_000;

/// How long the player wants no sound, paused or stopped, before it closes
/// the output: long enough that a pause to answer the door keeps the
/// device awake and resumes at once, short enough that a laptop's battery,
/// Bluetooth headphones or a USB DAC are let go soon after. See "Audio
/// pipeline" in docs/internals/playback.md.
pub const CLOSE_OUTPUT_AFTER_MS: i64 = 30_000;

/// How often a progress event goes out while playing.
const PROGRESS_EVERY_MS: i64 = 1_000;

/// Previous restarts the track when it is further in than this, and goes
/// back an entry otherwise.
const RESTART_AFTER_MS: i64 = 3_000;

/// Restarts waiting on their receipts that the player remembers, the oldest
/// forgotten first.
pub(crate) const RESTARTS_REMEMBERED: usize = 64;

/// Entries that fail one after another before the player stops.
const FAILURES_BEFORE_STOP: u32 = 3;

/// What the player is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Nothing is playing, and play starts the entry from its beginning.
    Stopped,
    /// The entry is playing.
    Playing,
    /// The entry is paused where it was.
    Paused,
    /// The entry is to play, and waits for its master to be fetched: on a
    /// satellite, pulled from the hub.
    Buffering,
}

impl Status {
    /// The status as the contract writes it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Buffering => "buffering",
        }
    }

    /// Whether the player means to make sound: it plays, or it waits for
    /// the master it is to play.
    pub const fn wants_sound(self) -> bool {
        matches!(self, Self::Playing | Self::Buffering)
    }
}

/// A master the player waits for: the queue entry it is for, its
/// appearance, and which attempt to play that entry it is for, so that a
/// fetch handed back late answers only the attempt that asked. See
/// [`Player::wanted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fetch {
    /// The queue entry.
    pub entry: Id,
    /// The track it plays.
    pub appearance: Id,
    /// The attempt, counted by the player.
    attempt: u64,
    /// A replacement for a fetched copy that failed to open.
    retry: bool,
    /// Where it is to play from.
    pub position_ms: i64,
    /// Whether it is the entry after the one that plays.
    pub next: bool,
}

/// What opening an entry came to.
enum Opened {
    /// A copy opened. `began_unsaid` is true when it continues a held listen
    /// whose `Began` event waits for its first frame.
    Loaded {
        loaded: Box<Loaded>,
        began_unsaid: bool,
    },
    /// None did, for this reason.
    Failed(RenderError),
    /// None is here yet, and one can be fetched.
    Elsewhere { retry: bool },
    /// The catalog could not be reached right now; no track is to blame.
    Unavailable(String),
}

/// Which way a skip goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// To the next entry.
    Next,
    /// To the previous one, or the start of this one.
    Previous,
}

/// What the player is given when it starts, besides the stores.
#[derive(Debug, Clone)]
pub struct PlayerSetup {
    /// This server, which every listen names as where it was played.
    pub server_id: Id,
    /// The player this is: the server's own has the server's ID, and an
    /// external player one of its own. Its queue, its session and its
    /// listens are kept by it.
    pub player_id: Id,
    /// The hardware the sound comes out of, and how that hardware plays it,
    /// for a listen to record. `None` for the server's own output; external
    /// and platform callers pass the hardware and route when known.
    pub device: Option<(CaptureHardwareKind, CapturePlayedVia)>,
    /// The operating system of the device rendering the sound, when known
    /// (`Some(current_platform())` for local playback; `None` for external
    /// network renderers).
    pub platform: Option<Platform>,
    /// This run of the server. A listen names the machine's boot, which
    /// its monotonic clock counts from, and this run only where the
    /// machine's cannot be read.
    pub run: Id,
    /// The wall clock listens are stamped with.
    pub clock: Arc<dyn Clock>,
    /// The monotonic clock and the zone.
    pub timekeeper: Arc<dyn Timekeeper>,
    /// What listen IDs are made from.
    pub entropy: Arc<dyn Entropy>,
    /// How often an open listen is saved while it plays.
    pub checkpoint_every_ms: i64,
    /// How long the player wants no sound before it closes the output:
    /// [`CLOSE_OUTPUT_AFTER_MS`], but for a test.
    pub close_output_after_ms: i64,
}

/// The track in an entry, with the copy that was opened for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NowPlaying {
    /// The entry.
    pub entry_id: Id,
    /// Its place in the queue, from 0.
    pub index: usize,
    /// What the track shows, when the library still has it.
    pub track: Option<TrackDisplay>,
    /// The copy that is open, while one is.
    pub format: Option<Format>,
}

/// The player's state, whole: what a client is sent.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerState {
    /// Counts the changes to this state.
    pub revision: u64,
    /// What it is doing.
    pub status: Status,
    /// The entry it is on.
    pub current: Option<NowPlaying>,
    /// Where in that entry.
    pub position_ms: i64,
    /// How long the entry's track is, when that is known.
    pub duration_ms: Option<i64>,
    /// Counts the changes to the queue.
    pub queue_revision: i64,
    /// How many entries the queue has.
    pub queue_length: usize,
    /// Whether the queue plays in its stored shuffled order.
    pub shuffle: bool,
    /// Repeat.
    pub repeat: Repeat,
    /// The output: its name, rate and channels.
    pub output: (String, u32, u32),
    /// How the output plays.
    pub output_mode: OutputMode,
    /// What is wrong with the output, while something is.
    pub output_failing: Option<OutputFailing>,
    /// The player's own volume, 0 to 1.
    pub volume: f64,
    /// Whether it is muted.
    pub muted: bool,
    /// Counts the jumps within an entry that were asked for: a seek, or a
    /// previous that starts the track again. Not kept across a restart.
    pub seeks: u64,
}

/// The output could not be opened, or went away: since when, and what it
/// said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputFailing {
    /// When it first failed, as Unix milliseconds.
    pub since_ms: i64,
    /// What it said the last time, for display.
    pub detail: String,
    /// Why, where that is known.
    pub reason: Option<OutputProblemReason>,
    /// What took the device over, as the device names it.
    pub source: Option<String>,
}

/// What a command answers with once it has been carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// The queue's revision after it.
    pub queue_revision: i64,
    /// The entry the player is on after it.
    pub entry: Option<Id>,
}

/// What a client is told about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayerEvent {
    /// The state changed.
    State,
    /// Where the playing entry is, about once a second.
    Progress {
        /// The entry.
        entry: Id,
        /// Where in it.
        position_ms: i64,
        /// Whether it is playing.
        playing: bool,
    },
    /// The queue changed.
    Queue(i64),
    /// A track began to be heard, a gapless join to it included, or was
    /// heard again after a pause: what Last.fm's "now playing" is sent
    /// for. A seek within a track says nothing.
    Began {
        /// The track appearance.
        appearance: Id,
        /// The length of the copy playing.
        duration_ms: i64,
    },
    /// A listen was closed and waits to be delivered.
    ListenClosed,
    /// A track could not be played, or stopped before its end.
    Failed {
        /// The entry.
        entry: Id,
        /// Why, for the log.
        reason: String,
    },
}

/// What to play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayTracks {
    /// The track appearances, in queue order.
    pub tracks: Vec<Id>,
    /// The one to start at, from 0. `None` is the first, or with shuffle
    /// on, any.
    pub start: Option<usize>,
    /// Why they were queued, and what from.
    pub context: (ContextKind, Option<Id>),
    /// The session that queued them.
    pub actor: Option<Id>,
    /// Shuffle on or off from now; `None` leaves it as it is.
    pub shuffle: Option<bool>,
    /// Whether the tracks were read from the library just now, as a view's
    /// are, and need not be looked up again.
    pub known: bool,
}

/// A command for the player, with its receipt.
pub struct Request {
    /// The command's ID and fingerprint.
    pub command: Command,
    /// The method, for the receipt.
    pub method: &'static str,
    /// What the command answers with, as JSON, from what it did.
    pub answer: Box<dyn FnOnce(Summary) -> String + Send>,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("command", &self.command)
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

/// What a command did: the answer to give, and the events to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    /// The answer, as JSON. For a command carried out before, the answer it
    /// was given then.
    pub answer: String,
    /// Whether it was carried out before and nothing was done now.
    pub replayed: bool,
    /// The events to send.
    pub events: Vec<PlayerEvent>,
}

/// A track that is loaded in the renderer.
#[derive(Debug, Clone)]
struct Loaded {
    /// The span playing it.
    span: u64,
    /// The file opened, and what the library read of it, to load it again
    /// where it was once a closed output is opened again.
    path: PathBuf,
    facts: FileFacts,
    /// The master the file is read from as it arrives, where it did when it
    /// was opened.
    arriving: Option<Arc<Arriving>>,
    meta: TrackMeta,
    format: Format,
    duration_ms: i64,
    /// Playhead and raw count at the start of this span or its last remote seek.
    from_ms: i64,
    from_count: u64,
    /// What a listen of it records, decided as it was loaded or prepared.
    listen: Started,
    /// The span's rendered audio, once it has ended.
    ended: Option<Played>,
}

/// The entry that follows the current one, opened to be joined to it:
/// `None` where it could not be, and it is then loaded when its turn comes.
#[derive(Debug, Clone)]
struct Prepared {
    entry_id: Id,
    loaded: Option<Loaded>,
    display: Option<TrackDisplay>,
}

/// Active track state held only while `Playing` or `Paused(Loaded)`.
#[derive(Debug, Clone)]
struct ActiveTrack {
    loaded: Loaded,
    /// The entry after it, opened to follow it with no gap.
    prepared: Option<Prepared>,
    /// The master the entry after it waits for, fetched once the current
    /// one is heard.
    fetching_next: Option<Fetch>,
    /// Whether the output has been opened afresh since the last play, in
    /// place of one gone stale: it is done once a play.
    reopened_stale: bool,
    /// Whether the listen carried on by a resume is to be said to begin
    /// once its first frame is heard, its output having been opened again.
    began_unsaid: bool,
    /// How the loaded track's audio ran out, and whether any of it was
    /// heard: the tick moves on from it.
    ran_out: Option<(End, bool)>,
}

/// Track state held while paused.
#[derive(Debug)]
enum PausedTrack {
    /// A track is loaded in the renderer (or held across a closed output).
    Loaded(Box<ActiveTrack>),
    /// No track is loaded; paused idle (after restore, output failure, or shutdown).
    Idle,
    /// Paused while waiting for a master fetch or handoff load: play starts
    /// for the reason it was to start, not as a resume.
    Buffering {
        fetching: Option<Fetch>,
        start_handoff: bool,
    },
}

/// Explicit playback lifecycle state machine.
#[derive(Debug)]
enum Phase {
    Stopped,
    Playing(Box<ActiveTrack>),
    Buffering {
        /// The master the current entry waits for, while buffering.
        fetching: Option<Fetch>,
        /// Why the current entry's fetch failed, while the player moves on from it.
        unfetched: Option<(Id, String)>,
        start_handoff: bool,
    },
    Paused(PausedTrack),
}

impl Phase {
    fn buffering(fetching: Option<Fetch>) -> Self {
        Self::Buffering {
            fetching,
            unfetched: None,
            start_handoff: false,
        }
    }

    fn paused_buffering(fetching: Option<Fetch>, start_handoff: bool) -> Self {
        Self::Paused(PausedTrack::Buffering {
            fetching,
            start_handoff,
        })
    }

    fn status(&self) -> Status {
        match self {
            Self::Stopped => Status::Stopped,
            Self::Buffering { .. } => Status::Buffering,
            Self::Playing(_) => Status::Playing,
            Self::Paused(_) => Status::Paused,
        }
    }

    fn active(&self) -> Option<&ActiveTrack> {
        match self {
            Self::Playing(a) | Self::Paused(PausedTrack::Loaded(a)) => Some(a),
            _ => None,
        }
    }

    fn active_mut(&mut self) -> Option<&mut ActiveTrack> {
        match self {
            Self::Playing(a) | Self::Paused(PausedTrack::Loaded(a)) => Some(a),
            _ => None,
        }
    }

    fn loaded(&self) -> Option<&Loaded> {
        self.active().map(|a| &a.loaded)
    }

    fn loaded_mut(&mut self) -> Option<&mut Loaded> {
        self.active_mut().map(|a| &mut a.loaded)
    }

    fn fetching(&self) -> Option<Fetch> {
        match self {
            Self::Buffering { fetching, .. }
            | Self::Paused(PausedTrack::Buffering { fetching, .. }) => *fetching,
            _ => None,
        }
    }

    fn pause_playing(&mut self) {
        *self = match std::mem::replace(self, Self::Stopped) {
            Self::Playing(a) => Self::Paused(PausedTrack::Loaded(a)),
            Self::Buffering {
                fetching,
                start_handoff,
                ..
            } => Self::paused_buffering(fetching, start_handoff),
            other => other,
        };
    }

    fn resume_paused(&mut self) -> bool {
        match std::mem::replace(self, Self::Stopped) {
            Self::Paused(PausedTrack::Loaded(mut a)) => {
                a.reopened_stale = false;
                let unsaid = a.began_unsaid;
                *self = Self::Playing(a);
                unsaid
            }
            other => {
                *self = other;
                false
            }
        }
    }
}

/// The player.
#[derive(Debug)]
pub struct Player {
    setup: PlayerSetup,
    renderer: Box<dyn Renderer>,
    phase: Phase,
    queue: Queue,
    repeat: Repeat,
    current: Option<usize>,
    /// Where the current entry is while nothing is loaded.
    position_ms: i64,
    /// The last few copies fetched, by appearance, newest last, whichever
    /// attempt asked for them: one is opened as it is when the hub offers
    /// none that is here, so a track fetched plays whether or not the hub
    /// still answers.
    fetched: Vec<(Fetch, Copy)>,
    /// Fetches asked for so far.
    attempts: u64,
    display: Option<TrackDisplay>,
    /// Every listen, folded from what the output said.
    recorder: Recorder,
    /// How far the span in hand had played when the output was last asked.
    progress: Progress,
    /// Since when the player has wanted no sound, on the monotonic clock.
    quiet_since: Option<i64>,
    /// Whether the player closed the output and has loaded nothing since.
    /// With a track loaded, paused, play opens it again and loads that
    /// track where it was, carrying its listen on.
    output_closed: bool,
    /// The last span handed down, by its number.
    span: u64,
    /// Why saving fails, from the first save that failed until one works:
    /// what the record's sign says. The next save tries again.
    save_failing: Option<String>,
    #[cfg(any(test, feature = "test-support"))]
    fail_at_position_ms: Option<i64>,
    #[cfg(any(test, feature = "test-support"))]
    fail_saves_after_ms: Option<i64>,
    /// What is wrong with the output, from when it first went or could
    /// not be opened until a track is opened on it.
    output_failing: Option<OutputFailing>,
    /// The listen a resume of the current entry continues.
    resume_listen: Option<Id>,
    taken_at: Option<(Id, (i64, i64))>,
    /// Whether the device was played on at the device, and what was taken
    /// from the player for a move has not been forgotten since.
    went_on: bool,
    /// Why the next track loaded starts.
    start_reason: StartReason,
    listener: Option<Id>,
    queue_revision: i64,
    revision: u64,
    seeks: u64,
    /// The Previous commands that restarted the track but failed before
    /// their receipts were written. One sent again restarts the track again
    /// rather than finding it near its start and going back an entry.
    restarted: VecDeque<Command>,
    failures_in_a_row: u32,
    last_progress_mono: i64,
    last_progress_sent: Option<(Id, i64, bool)>,
    volume: f64,
    muted: bool,
    /// What calls that failed had said before they failed, for
    /// [`settle`](Player::settle) to say.
    unsaid: Vec<PlayerEvent>,
}

fn no_library() -> Error {
    Error::NoLibrary
}

/// This server's roots, by name.
pub(super) fn roots(server: &ServerStore) -> Result<HashMap<String, PathBuf>, Error> {
    Ok(server
        .roots()?
        .into_iter()
        .map(|(name, path)| (name, PathBuf::from(path)))
        .collect())
}

/// The ReplayGain an entry plays at: its album's when it was queued as an
/// album, so the album keeps its own dynamics, and its track's otherwise.
fn gain_for(entry: &Entry) -> ReplayGain {
    match entry.context_kind {
        ContextKind::Album => ReplayGain::Album,
        _ => ReplayGain::Track,
    }
}

/// What an output that shows what it plays is told of a copy, and of the
/// track it is a copy of.
fn meta(display: Option<&TrackDisplay>, copy: &Copy, path: &Path) -> TrackMeta {
    let duration_ms = Some(copy.duration_ms)
        .filter(|ms| *ms > 0)
        .or_else(|| display?.duration_ms);
    TrackMeta {
        title: display.and_then(|track| track.title.clone()),
        artist: display.and_then(|track| track.artist.clone()),
        album: display.and_then(|track| track.album.clone()),
        duration_ms: duration_ms.and_then(|ms| u64::try_from(ms).ok()),
        art_id: display.and_then(|track| track.art),
        mime: mime_of(path).map(str::to_owned),
        size_bytes: copy.facts.size_bytes,
        sample_rate_hz: copy.audio.sample_rate_hz,
        bit_depth: copy.audio.bit_depth,
        channels: copy.audio.channels,
    }
}

/// How long the copy opened is: as the library knows it, or failing that
/// as its container says.
fn duration_of(copy: &Copy, format: &Format) -> i64 {
    if copy.duration_ms > 0 {
        copy.duration_ms
    } else {
        format
            .duration_ms
            .and_then(|ms| i64::try_from(ms).ok())
            .unwrap_or(0)
    }
}

/// Whether a listen that ended for `reason` is what playing the entry again
/// continues: one cut off by a shutdown or by the output going away.
fn resumable(reason: EndReason) -> bool {
    matches!(reason, EndReason::Shutdown | EndReason::OutputLost)
}

impl Player {
    /// The player as the last run left it: any listen of it left open is
    /// closed as a crash, and the queue and the place in it are back, paused.
    /// Nothing plays until it is asked to, and nothing is written of an
    /// external player that has never been used. See "Recording a listen" in
    /// docs/internals/playback.md.
    pub fn restore(
        setup: PlayerSetup,
        mut renderer: Box<dyn Renderer>,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<(Self, Vec<Id>), Error> {
        let player_id = setup.player_id;
        let crashed = close_crashed_listens_of(server, player_id)?;
        let session = playback_session(server, player_id)?;
        let (volume, muted) = (session.volume, session.muted);
        // A device that renders for itself keeps its own volume, and says it.
        if renderer.mode() == OutputMode::Shared {
            renderer.set_output_volume(volume as f32, muted, VolumeAsked::BOTH);
        }
        let queue = Queue::new(queue(server, player_id)?, session.shuffle);
        let listener = match (session.listener, library) {
            (Some(listener), _) => Some(listener),
            (None, Some(library)) => {
                let first = library.first_listener()?;
                if let Some(first) = first
                    && player_id == setup.server_id
                {
                    set_listener(server, player_id, first)?;
                }
                first
            }
            (None, None) => None,
        };
        let current = session
            .current
            .and_then(|row| queue.iter().position(|entry| entry.row == row));
        let mono = setup.timekeeper.mono_ms();
        let mut player = Self {
            setup,
            renderer,
            phase: if current.is_some() {
                Phase::Paused(PausedTrack::Idle)
            } else {
                Phase::Stopped
            },
            queue,
            repeat: session.repeat,
            current,
            position_ms: session.position_ms,
            fetched: Vec::new(),
            attempts: 0,
            display: None,
            recorder: Recorder::default(),
            progress: Progress::default(),
            quiet_since: None,
            output_closed: false,
            span: 0,
            save_failing: None,
            #[cfg(any(test, feature = "test-support"))]
            fail_at_position_ms: None,
            #[cfg(any(test, feature = "test-support"))]
            fail_saves_after_ms: None,
            output_failing: None,
            resume_listen: session.resume_listen,
            taken_at: None,
            went_on: false,
            start_reason: StartReason::UserPick,
            listener,
            queue_revision: session.queue_revision,
            revision: u64::try_from(session.state_revision).unwrap_or(0),
            seeks: 0,
            restarted: VecDeque::new(),
            failures_in_a_row: 0,
            last_progress_mono: mono,
            last_progress_sent: None,
            volume,
            muted,
            unsaid: Vec::new(),
        };
        player.display = player.read_display(library);
        Ok((player, crashed))
    }

    /// Attaches a cancellation coordinator checked when opening the output.
    pub fn set_open_cancel(&mut self, cancel: Arc<OpenCancel>) {
        self.renderer.set_open_cancel(cancel);
    }

    /// Whether this player needs periodic ticks (playing, buffering, open
    /// output awaiting idle-close, unsaved listen, or pending paused handoff
    /// display lookup). Idle players — including restored players and paused
    /// players with a saved held listen after idle-close — sleep on their
    /// actor notifier with zero polling.
    pub fn needs_tick(&self) -> bool {
        self.status().wants_sound()
            || (!self.output_closed && self.span > 0)
            || self.recorder.has_pending_save()
            || self.save_failing.is_some()
            || matches!(
                self.phase,
                Phase::Paused(PausedTrack::Buffering {
                    start_handoff: true,
                    ..
                })
            )
    }

    fn read_display(&self, library: Option<&dyn Catalog>) -> Option<TrackDisplay> {
        let entry = self.entry()?;
        library?.track(entry.appearance).ok().flatten()
    }

    fn entry(&self) -> Option<&Entry> {
        self.queue.get(self.current?)
    }

    fn entry_mut(&mut self) -> Option<&mut Entry> {
        self.queue.get_mut(self.current?)
    }

    fn entry_row(&self) -> Option<i64> {
        self.entry().map(|entry| entry.row)
    }

    /// Where the player waits with nothing loaded, as it is saved.
    fn waits_at(&self) -> (Option<i64>, i64, Option<Id>) {
        (self.entry_row(), self.position_ms, self.resume_listen)
    }

    /// Where the current entry is, as far as the output had played when
    /// last asked.
    fn position(&self) -> i64 {
        let Some(loaded) = self.phase.loaded() else {
            return self.position_ms;
        };
        let played = match loaded.ended {
            Some(played) => played,
            None if self.progress.span == loaded.span => self.progress.played,
            None => Played::default(),
        };
        let heard = played.saturating_sub(loaded.from_count).to_ms();
        loaded
            .from_ms
            .saturating_add(heard)
            .min(loaded.duration_ms.max(loaded.from_ms))
    }

    /// The player this is: its queue, its session and its listens are kept
    /// by this ID.
    pub fn player_id(&self) -> Id {
        self.setup.player_id
    }

    /// Whether it plays, is paused, is stopped or waits for a master.
    pub fn status(&self) -> Status {
        self.phase.status()
    }

    /// What the current entry shows, if anything.
    pub fn current_display(&self) -> Option<TrackDisplay> {
        self.display.clone()
    }

    /// The track of the current entry, playing or not.
    pub fn current_appearance(&self) -> Option<Id> {
        self.entry().map(|entry| entry.appearance)
    }

    /// The track of the current entry while what it shows is not known: on a
    /// satellite, one restored or moved to that nothing here says it of. It is
    /// read off the player and handed back with [`show`](Self::show).
    pub fn unshown(&self) -> Option<Id> {
        self.current_appearance().filter(|_| self.display.is_none())
    }

    /// Shows `track` for the current entry, if that is of `appearance` and
    /// shows nothing yet. Returns whether the state changed.
    pub fn show(&mut self, appearance: Id, track: TrackDisplay) -> bool {
        let shown = self.unshown() == Some(appearance);
        if shown {
            self.display = Some(track);
            self.revision += 1;
        }
        shown
    }

    /// The files this player has open or will open again to play on: of the
    /// track loaded, of the one prepared to follow it, and the masters
    /// fetched for the current or following entry that it has yet to open.
    pub fn files(&self) -> Vec<PathBuf> {
        let prepared = self
            .phase
            .active()
            .and_then(|a| a.prepared.as_ref())
            .and_then(|prepared| prepared.loaded.as_ref());
        let next = self.following().and_then(|index| self.queue.get(index));
        let upcoming = [
            self.current_appearance(),
            next.map(|entry| entry.appearance),
        ];
        let fetched = self
            .fetched
            .iter()
            .filter(|(fetch, _)| upcoming.contains(&Some(fetch.appearance)))
            .filter_map(|(_, copy)| copy.own_file());
        [self.phase.loaded(), prepared]
            .into_iter()
            .flatten()
            .map(|loaded| loaded.path.as_path())
            .chain(fetched)
            .map(Path::to_path_buf)
            .collect()
    }

    /// Applies fresh rating/loved values for the current track, read off the
    /// player lock. Returns whether the displayed state changed.
    pub fn apply_said_again(&mut self, appearance: Id, rating: Option<i64>, loved: bool) -> bool {
        let Some(display) = &mut self.display else {
            return false;
        };
        if display.appearance != appearance {
            return false;
        }
        let changed = (display.rating, display.loved) != (rating, loved);
        if changed {
            display.rating = rating;
            display.loved = loved;
            self.revision += 1;
        }
        changed
    }

    /// Sets the listener when none is known yet (for example, fetched from a
    /// hub before taking the player lock).
    pub fn set_listener(&mut self, listener: Id) {
        if self.listener.is_none() {
            self.listener = Some(listener);
        }
    }

    /// The state, whole.
    pub fn state(&self) -> PlayerState {
        let loaded = self.phase.loaded();
        let current = self.current.and_then(|index| {
            let entry = self.queue.get(index)?;
            Some(NowPlaying {
                entry_id: entry.entry_id,
                index,
                track: self.display.clone(),
                format: loaded.map(|loaded| loaded.format.clone()),
            })
        });
        PlayerState {
            revision: self.revision,
            status: if self.starved() {
                Status::Buffering
            } else {
                self.status()
            },
            current,
            position_ms: self.position(),
            duration_ms: match loaded {
                Some(loaded) => Some(loaded.duration_ms),
                None => self.display.as_ref().and_then(|track| track.duration_ms),
            },
            queue_revision: self.queue_revision,
            queue_length: self.queue.len(),
            shuffle: self.queue.shuffled(),
            repeat: self.repeat,
            output: (
                self.renderer.name(),
                self.renderer.rate(),
                self.renderer.channels(),
            ),
            output_mode: self.renderer.mode(),
            output_failing: self.output_failing.clone(),
            volume: self.volume,
            muted: self.muted,
            seeks: self.seeks,
        }
    }

    /// The listen that is open, by its ID.
    pub fn open_listen(&self) -> Option<Id> {
        self.recorder.open().map(|listen| listen.started.listen_id)
    }

    /// Returns the live output pipeline snapshot (when open), any current
    /// output failure, and any unreported glitch deltas read in memory without
    /// mutating renderer state or emitting logs.
    pub fn output_runtime(
        &self,
    ) -> (
        Option<OutputRuntime>,
        Option<OutputFailing>,
        super::renderer::PendingAudioGlitches,
    ) {
        (
            self.renderer.output_runtime(),
            self.output_failing.clone(),
            self.renderer.pending_glitches(),
        )
    }

    /// Whether the loaded track's audio has run out, and the next tick
    /// moves on from it.
    #[cfg(test)]
    pub(crate) fn moving_on(&self) -> bool {
        self.phase.active().is_some_and(|a| a.ran_out.is_some())
    }

    fn summary(&self) -> Summary {
        Summary {
            queue_revision: self.queue_revision,
            entry: self.entry().map(|entry| entry.entry_id),
        }
    }

    /// Whether the player's playhead is advancing: playing, not lost, and not
    /// waiting for its renderer to prime or settle.
    pub fn progress_playing(&self) -> bool {
        matches!(self.phase, Phase::Playing(_))
            && self.progress.lost.is_none()
            && !self
                .phase
                .loaded()
                .is_some_and(|loaded| self.progress.span == loaded.span && self.progress.waiting)
    }

    /// Whether the track that plays waits for more of its master to arrive.
    /// Its place and its listen are kept, and it goes on by itself.
    fn starved(&self) -> bool {
        matches!(self.phase, Phase::Playing(_))
            && self
                .phase
                .loaded()
                .is_some_and(|loaded| self.progress.span == loaded.span && self.progress.starved)
    }

    fn push_progress(&mut self, entry: Id, mono: i64, events: &mut Vec<PlayerEvent>) {
        let position_ms = self.position();
        let playing = self.progress_playing();
        self.last_progress_mono = mono;
        self.last_progress_sent = Some((entry, position_ms, playing));
        events.push(PlayerEvent::Progress {
            entry,
            position_ms,
            playing,
        });
    }

    fn changed(&mut self, events: &mut Vec<PlayerEvent>) {
        self.note_quiet();
        self.revision += 1;
        if !events.contains(&PlayerEvent::State) {
            events.push(PlayerEvent::State);
        }
        if let Some(entry) = self.entry().map(|entry| entry.entry_id) {
            let mono = self.setup.timekeeper.mono_ms();
            self.push_progress(entry, mono, events);
        } else {
            self.last_progress_sent = None;
        }
    }

    /// Takes in what the output did since it was last asked, then saves the
    /// listens if a save is due. Every command and tick does this first.
    pub(super) fn sync(&mut self, server: &ServerStore, events: &mut Vec<PlayerEvent>) {
        self.take_in(events);
        if self.went_on && forget_player_takes(server, self.setup.player_id).is_ok() {
            self.went_on = false;
        }
        self.save(server, events);
    }

    /// Folds what the output said into the listens, in order, and follows
    /// the loaded track: one that ran into the track prepared after it
    /// makes that the current entry, and one whose audio ran out is moved
    /// on from by the tick.
    fn take_in(&mut self, events: &mut Vec<PlayerEvent>) {
        let starved = self.starved();
        let waiting_span = self
            .phase
            .loaded()
            .filter(|loaded| self.progress.span == loaded.span && self.progress.waiting)
            .map(|loaded| loaded.span);
        let progress = self.renderer.progress();
        let said = self.renderer.drain();
        self.progress = progress;
        // One reading of each clock dates all that was said. A stamp can
        // be later than now: the output stamps a buffer as it will play.
        let now = i128::from(self.renderer.now());
        let (mono, wall) = (self.setup.timekeeper.mono_ms(), self.setup.clock.now_ms());
        let time = |at: u64| {
            let ago = (now - i128::from(at)).div_euclid(1_000_000);
            let ago = i64::try_from(ago).unwrap_or(i64::MAX);
            (wall.saturating_sub(ago), mono.saturating_sub(ago))
        };
        for event in &said {
            let closed = self.recorder.last_closed();
            let open = self.recorder.open().map(|listen| listen.started.listen_id);
            self.recorder.fold(event, &time);
            let heard = self.recorder.last_closed() != closed;
            self.follow(event, heard, events);
            self.mirror(event, events);
            // A new listen, not a seek within the one open, or one a resume
            // carried on through an output opened again.
            if matches!(event, Event::Began { .. })
                && (self
                    .phase
                    .active_mut()
                    .is_some_and(|a| std::mem::take(&mut a.began_unsaid))
                    | (self.recorder.open().map(|listen| listen.started.listen_id) != open))
                && let Some(began) = self.began()
            {
                events.push(began);
            }
        }
        if let Some(span) = waiting_span
            && self.progress.span == span
            && !self.progress.waiting
            && self
                .phase
                .loaded()
                .is_some_and(|loaded| loaded.span == span && loaded.ended.is_none())
            && self.progress_playing()
            && let Some(entry) = self.entry().map(|entry| entry.entry_id)
            && self.last_progress_sent != Some((entry, self.position(), true))
        {
            self.push_progress(entry, mono, events);
        }
        if self.starved() != starved {
            self.changed(events);
        }
    }

    /// What the open listen is heard as, to say it began.
    fn began(&self) -> Option<PlayerEvent> {
        self.recorder.open().map(|listen| PlayerEvent::Began {
            appearance: listen.started.appearance,
            duration_ms: listen.started.track_duration_ms,
        })
    }

    fn follow(&mut self, event: &Event, heard: bool, events: &mut Vec<PlayerEvent>) {
        let Event::Ended {
            span, played, end, ..
        } = event
        else {
            return;
        };
        let Some(active) = self.phase.active_mut().filter(|a| a.loaded.span == *span) else {
            return;
        };
        active.loaded.ended = Some(*played);
        match end {
            End::Joined { next } | End::Skipped { next } => self.joined(*next, events),
            End::Drained | End::Failed(_) => active.ran_out = Some((end.clone(), heard)),
            End::Replaced => {}
        }
    }

    /// Follows what was done at the device. A pause there is a pause of the
    /// listen's, and playing on there resumes it; either changes nothing
    /// where the player has no track on the device, or is as it says
    /// already. The volume is the device's, so it is shown and not saved:
    /// the device says it again after a restart.
    fn mirror(&mut self, event: &Event, events: &mut Vec<PlayerEvent>) {
        let on_device = self.phase.loaded().is_some() && !self.output_closed;
        match *event {
            Event::RemoteSeek {
                span,
                played,
                position_ms,
            } => {
                if let Some(loaded) = self.phase.loaded_mut().filter(|l| l.span == span) {
                    loaded.from_ms = i64::try_from(position_ms).unwrap_or(i64::MAX);
                    loaded.from_count = played.count();
                    self.seeks += 1;
                    self.taken_at = None;
                    self.changed(events);
                }
            }
            Event::RemotePaused if on_device && matches!(self.phase, Phase::Playing(_)) => {
                self.recorder.paused();
                self.phase.pause_playing();
                self.changed(events);
            }
            Event::RemoteResumed if on_device && matches!(self.phase, Phase::Paused(_)) => {
                let unsaid = self.phase.resume_paused();
                self.taken_at = None;
                self.went_on = true;
                if !unsaid {
                    events.extend(self.began());
                }
                self.changed(events);
            }
            Event::RemoteVolume { volume, muted } if volume.is_finite() => {
                let volume = f64::from(volume.clamp(0.0, 1.0));
                if (self.volume, self.muted) != (volume, muted) {
                    (self.volume, self.muted) = (volume, muted);
                    self.changed(events);
                }
            }
            _ => {}
        }
    }

    /// The track in hand ran into the one prepared after it, which plays
    /// now. The entry is found by its ID wherever an edit has put it since;
    /// one taken out of the queue meanwhile is let go by the next tick.
    fn joined(&mut self, next: u64, events: &mut Vec<PlayerEvent>) {
        let prepared = self.phase.active_mut().and_then(|a| a.prepared.take());
        let index = prepared
            .as_ref()
            .and_then(|prepared| self.queue.index_of(prepared.entry_id));
        match (prepared, index) {
            (
                Some(Prepared {
                    loaded: Some(loaded),
                    display,
                    ..
                }),
                Some(index),
            ) if loaded.span == next => {
                if let Some(cur) = self.phase.loaded_mut() {
                    *cur = loaded;
                }
                self.display = display;
                self.current = Some(index);
                self.position_ms = 0;
                self.resume_listen = None;
                self.failures_in_a_row = 0;
                self.changed(events);
            }
            _ => {
                if let Some(a) = self.phase.active_mut() {
                    a.ran_out = Some((End::Joined { next }, false));
                }
            }
        }
    }

    /// Saves the listens and the player's place, if a save is due: a listen
    /// opened or closed, was sought or paused, or has played five seconds
    /// since. One that fails is tried again at the next.
    fn save(&mut self, server: &ServerStore, events: &mut Vec<PlayerEvent>) {
        let live = self.recorder.live(self.progress);
        if !self.recorder.due(live, self.setup.checkpoint_every_ms) {
            return;
        }
        match self.save_checkpoint(server, live) {
            Ok(()) => {
                self.save_failing = None;
                if self.recorder.saved(live) {
                    events.push(PlayerEvent::ListenClosed);
                }
            }
            Err(error) => self.save_failing = Some(error.to_string()),
        }
    }

    fn save_checkpoint(&self, server: &ServerStore, live: Played) -> Result<(), Error> {
        #[cfg(any(test, feature = "test-support"))]
        if self
            .fail_saves_after_ms
            .is_some_and(|limit| self.position() >= limit)
        {
            return Err(Error::Io(std::io::Error::other(
                "a test asked for saves to fail",
            )));
        }
        save_listens(
            server,
            self.setup.player_id,
            self.recorder.unsaved(live),
            (self.entry_row(), self.position(), self.resume_listen),
            self.setup.timekeeper.mono_ms(),
        )
    }

    /// Stops with [`Error::FailPoint`] on reaching this playback position.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_crash_at(mut self, position_ms: Option<i64>) -> Self {
        self.fail_at_position_ms = position_ms;
        self
    }

    /// Makes listen saves fail once playback reaches this position.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_save_failure(mut self, after_ms: Option<i64>) -> Self {
        self.fail_saves_after_ms = after_ms;
        self
    }

    /// Why the player's saves are failing, while they are: from the first
    /// that failed until one works. Nothing else that goes wrong in a tick
    /// is said here.
    pub fn save_failing(&self) -> Option<&str> {
        self.save_failing.as_deref()
    }

    /// What a listen of `copy` for `entry` records, all but when it starts:
    /// decided now, as the track is loaded or prepared.
    fn facts(&self, entry: &Entry, copy: &Copy, reason: StartReason) -> Result<Started, Error> {
        Ok(Started {
            listen_id: new_id(self.setup.clock.now_ms(), &*self.setup.entropy)?,
            entry: Some(entry.entry_id),
            listener: self.listener.ok_or(no_library())?,
            actor_session: entry.added_by,
            played_on_server: self.setup.server_id,
            player: self.setup.player_id,
            appearance: entry.appearance,
            asset: copy.asset,
            copy_kind: match self.renderer.mode() {
                OutputMode::Shared => CopyKind::Master,
                OutputMode::Direct => CopyKind::StreamMaster,
            },
            hardware_kind: self.setup.device.map(|(kind, _)| kind),
            via: self.setup.device.map(|(_, via)| via),
            output_name: None,
            platform: self.setup.platform,
            source_item: copy.source_item,
            source_revision: copy.revision_no,
            started_at_ms: 0,
            zone_name: self.setup.timekeeper.zone(),
            started_mono_ms: 0,
            boot: crate::timekeeping::clock_boot(&*self.setup.timekeeper, self.setup.run),
            start_reason: reason,
            continues: self.resume_listen.filter(|_| reason == StartReason::Resume),
            start_position_ms: 0,
            track_duration_ms: copy.duration_ms,
            context_kind: entry.context_kind,
            context_uuid: entry.context_uuid,
            shuffle: self.queue.shuffled(),
            library: None,
        })
    }

    /// The number of a span about to be handed down.
    fn next_span(&mut self) -> u64 {
        self.span += 1;
        self.span
    }

    /// Says what a span handed down is, before the output can say anything
    /// of it, stamping the renderer's current output name on the listen.
    fn register(&mut self, span: u64, listen: &mut Started, from_ms: i64, continues: Option<Id>) {
        let name = self.renderer.name();
        listen.output_name = (!name.is_empty()).then_some(name);
        let spec = Span {
            listen: listen.clone(),
            continues,
            from_ms,
            end: None,
        };
        self.recorder.register(span, spec);
    }

    /// Leaves the current entry's track for `reason`: notes it as why the
    /// listen ends, lets the renderer go of the track and of one prepared
    /// after it, and takes in what the output said of both. A listen cut
    /// off by a shutdown or the output going away is what playing the
    /// entry again continues; any other end leaves nothing to continue.
    ///
    /// The track prepared is let go only once that is taken in: should the
    /// output have run on into it meanwhile, it is the entry left, and the
    /// place saved is in it.
    fn leave(&mut self, server: &ServerStore, reason: EndReason, events: &mut Vec<PlayerEvent>) {
        let before = self.recorder.last_closed();
        self.recorder.note(reason);
        if self.phase.loaded().is_some() {
            self.renderer.unload();
            self.take_in(events);
            self.position_ms = self.position();
        }
        // A listen held open across a closed output ends now.
        let now = (self.setup.clock.now_ms(), self.setup.timekeeper.mono_ms());
        self.recorder.close_held(reason, now);
        match &mut self.phase {
            Phase::Playing(_) => self.phase = Phase::buffering(None),
            Phase::Paused(PausedTrack::Loaded(_)) => self.phase = Phase::Paused(PausedTrack::Idle),
            Phase::Buffering { start_handoff, .. }
            | Phase::Paused(PausedTrack::Buffering { start_handoff, .. }) => {
                *start_handoff = false;
            }
            Phase::Paused(PausedTrack::Idle) | Phase::Stopped => {}
        }
        match self
            .recorder
            .last_closed()
            .filter(|_| self.recorder.last_closed() != before)
        {
            Some((listen, ended)) => self.resume_listen = resumable(ended).then_some(listen),
            None if !resumable(reason) => self.resume_listen = None,
            None => {}
        }
        self.save(server, events);
    }

    /// Opens the current entry at the current position and plays it. An
    /// entry none of whose copies opens is marked failed and the next is
    /// tried, and the player stops after three such entries in a row. An
    /// output that cannot be opened leaves the entry as it is, and the
    /// player paused on it where it was.
    fn start(
        &mut self,
        server: &ServerStore,
        library: &dyn Catalog,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        self.start_entry(server, library, events, true)
    }

    /// After a call that failed: says what it had said before it failed,
    /// pauses a player it left buffering on nothing it awaits, and says the
    /// state changed if that did, or if the call `changed` it, as a new
    /// revision. The server does this as every command or tick that fails
    /// returns, so that no call leaves the player stranded and what it did
    /// is said at once, whatever comes after.
    pub fn settle(&mut self, changed: bool, events: &mut Vec<PlayerEvent>) {
        events.append(&mut self.unsaid);
        if self.pause_if_stranded() || changed {
            self.changed(events);
        }
    }

    /// Runs a call with what it says. Should it fail, what it had said is
    /// kept for [`settle`](Self::settle): a track it began, a listen it
    /// closed or an entry it marked failed is said all the same.
    fn saying<T>(
        &mut self,
        call: impl FnOnce(&mut Self, &mut Vec<PlayerEvent>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut events = Vec::new();
        let done = call(self, &mut events);
        if done.is_err() {
            self.unsaid.append(&mut events);
        }
        done
    }

    /// Pauses a player left buffering on nothing it awaits, such as a fetch
    /// for the entry it left, so that play opens its entry again. Only a
    /// call that failed between leaving a track and starting another leaves
    /// it so, and no tick would move it on. A handoff still to start is left
    /// to the next tick. Whether it paused.
    fn pause_if_stranded(&mut self) -> bool {
        let stranded = matches!(self.phase, Phase::Buffering { fetching, start_handoff: false, .. }
            if fetching.is_none_or(|fetch| !self.awaits(fetch)));
        if stranded {
            self.phase = Phase::paused_buffering(None, false);
        }
        stranded
    }

    /// As [`start`](Self::start), preparing what follows before the track
    /// plays only if `prepare_first`: otherwise the next tick does.
    fn start_entry(
        &mut self,
        server: &ServerStore,
        library: &dyn Catalog,
        events: &mut Vec<PlayerEvent>,
        prepare_first: bool,
    ) -> Result<(), Error> {
        loop {
            let Some(entry) = self.entry().cloned() else {
                self.phase = Phase::Stopped;
                return Ok(());
            };
            // Another entry's track is not shown, should a read below fail.
            if self
                .display
                .as_ref()
                .is_some_and(|track| track.appearance != entry.appearance)
            {
                self.display = None;
            }
            if let Some(track) = library.track(entry.appearance)? {
                self.display = Some(track);
            }
            let held = self.recorder.held().is_some();
            let opened = self.open(&entry, library, &roots(server)?)?;
            // A held listen that another copy ended is saved at once.
            if held && self.recorder.held().is_none() {
                self.save(server, events);
            }
            match opened {
                Opened::Elsewhere { retry } => {
                    // It plays once its master is here: the fetch is done
                    // off the player, which answers meanwhile.
                    let fetch = self.ask(&entry, retry, Some(self.position_ms));
                    self.phase = Phase::buffering(Some(fetch));
                    return save_player_place(server, self.setup.player_id, self.waits_at());
                }
                Opened::Unavailable(why) => {
                    // The hub did not answer and no cached copy is here: do
                    // not blame the track or advance through the queue.
                    events.push(PlayerEvent::Failed {
                        entry: entry.entry_id,
                        reason: why,
                    });
                    self.phase = Phase::paused_buffering(None, false);
                    return save_player_place(server, self.setup.player_id, self.waits_at());
                }
                Opened::Loaded {
                    loaded,
                    began_unsaid,
                } => {
                    self.phase = Phase::Paused(PausedTrack::Loaded(Box::new(ActiveTrack {
                        loaded: *loaded,
                        prepared: None,
                        fetching_next: None,
                        reopened_stale: false,
                        began_unsaid,
                        ran_out: None,
                    })));
                    self.output_failing = None;
                    self.clear_failed(server, events)?;
                    // Consume the one-shot fetched copy so subsequent opens
                    // (jumps, skips, repeats, resumes after output close)
                    // always revalidate against the hub while online. When an
                    // immediately following distinct entry shares this exact
                    // appearance (e.g. the same track queued twice in a row),
                    // let the immediate `prepare_next` reuse the copy just
                    // validated and then forget it.
                    let repeating_same = self
                        .following()
                        .and_then(|index| self.queue.get(index))
                        .is_some_and(|next| next.entry_id == entry.entry_id);
                    if repeating_same {
                        self.forget_fetched_appearance(entry.appearance);
                    }
                    // Before it plays, so that its decoder has the next before
                    // it can reach its end, however short it is. A lookahead
                    // failure does not stop the current track from playing.
                    if prepare_first {
                        self.try_prepare_next(server, Some(library));
                    }
                    self.forget_fetched_appearance(entry.appearance);
                    self.renderer.play();
                    self.phase.resume_paused();
                    self.progress = self.renderer.progress();
                    self.failures_in_a_row = 0;
                    self.last_progress_mono = self.setup.timekeeper.mono_ms();
                    return Ok(());
                }
                Opened::Failed(failure) if failure.is_cancelled() => {
                    self.phase = Phase::paused_buffering(None, false);
                    return save_player_place(server, self.setup.player_id, self.waits_at());
                }
                // A listen held across a closed output ends as one the
                // output lost, and play continues it.
                Opened::Failed(failure)
                    if failure.is_output() && self.recorder.held().is_some() =>
                {
                    return self.lose_output(server, &failure, events);
                }
                Opened::Failed(failure) if failure.is_output() => {
                    self.output_failed(&failure, events);
                    // Where it waits, should it go down before it plays.
                    return save_player_place(server, self.setup.player_id, self.waits_at());
                }
                Opened::Failed(failure) => {
                    if self.recorder.held().is_some() {
                        let now = (self.setup.clock.now_ms(), self.setup.timekeeper.mono_ms());
                        self.recorder.close_held(EndReason::Error, now);
                        self.save(server, events);
                    }
                    events.push(PlayerEvent::Failed {
                        entry: entry.entry_id,
                        reason: failure.to_string(),
                    });
                    self.mark_failed(server, failure.reason, events)?;
                    self.failures_in_a_row += 1;
                    let next = self.current.and_then(|index| self.queue.after(index));
                    // With repeat all the last goes round to the first, as at
                    // the end of a track, but never to itself.
                    let round =
                        next.is_none() && self.repeat == Repeat::All && self.queue.len() > 1;
                    if self.failures_in_a_row >= FAILURES_BEFORE_STOP || (next.is_none() && !round)
                    {
                        self.phase = Phase::Stopped;
                        self.position_ms = 0;
                        self.resume_listen = None;
                        save_player_place(
                            server,
                            self.setup.player_id,
                            (self.entry_row(), 0, None),
                        )?;
                        return Ok(());
                    }
                    if round {
                        self.phase = Phase::buffering(None);
                        self.position_ms = 0;
                        self.resume_listen = None;
                        return self.wrap(StartReason::AutoAdvance, server, library, events);
                    }
                    self.current = next;
                    self.position_ms = 0;
                    self.resume_listen = None;
                    self.start_reason = StartReason::AutoAdvance;
                }
            }
        }
    }

    /// Opens the first copy of an entry that works, as a span of its own,
    /// or says that one must be fetched first.
    fn open(
        &mut self,
        entry: &Entry,
        library: &dyn Catalog,
        roots: &HashMap<String, PathBuf>,
    ) -> Result<Opened, Error> {
        let (mut copies, unreadable) = match library.copies(entry.appearance, self.setup.server_id)
        {
            Ok(copies) => (copies, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        let hub_unreachable = match &unreadable {
            Some(Error::HubUnreachable(why)) => Some(why.clone()),
            _ => None,
        };
        // Where the hub offers none that is here, a copy fetched for it
        // before is tried first, so it plays whether or not the hub still
        // answers.
        if !copies.iter().any(|copy| copy.path(roots).is_some()) {
            let kept = self.fetched_copy(entry.appearance);
            let failed = match &mut self.phase {
                Phase::Buffering { unfetched, .. } => {
                    unfetched.take_if(|(id, _)| *id == entry.entry_id)
                }
                _ => None,
            };
            match (kept.is_empty(), failed, unreadable) {
                (true, Some((_, why)), _) => {
                    return Ok(Opened::Failed(RenderError::new("no_copy_reachable", why)));
                }
                (true, None, Some(Error::HubUnreachable(why))) => {
                    return Ok(Opened::Unavailable(why));
                }
                (true, None, Some(error)) => {
                    return Ok(Opened::Failed(RenderError::new(
                        "unreadable",
                        error.to_string(),
                    )));
                }
                _ => drop(copies.splice(0..0, kept)),
            }
        }
        self.renderer.set_replay_gain(gain_for(entry));
        let mut failure = RenderError::new("no_copy_reachable", "no file of this track is here");
        let from_ms = self.position_ms.max(0);
        let mut elsewhere = false;
        let mut retry = false;
        for copy in copies {
            let Some(path) = copy.path(roots) else {
                elsewhere |= copy.is_elsewhere();
                continue;
            };
            let listen = self.facts(entry, &copy, self.start_reason)?;
            let span = self.next_span();
            let start = u64::try_from(from_ms).unwrap_or(0);
            let meta = meta(self.display.as_ref(), &copy, &path);
            // A load opens the output, should the player have closed it.
            self.output_closed = false;
            let arriving = copy.arriving().cloned();
            let loaded = match &arriving {
                Some(arriving) => self
                    .renderer
                    .load_arriving(&path, arriving, &meta, start, span),
                None => self.renderer.load(&path, copy.facts, &meta, start, span),
            };
            match loaded {
                Ok(format) => {
                    let duration_ms = duration_of(&copy, &format);
                    let mut listen = Started {
                        track_duration_ms: duration_ms,
                        ..listen
                    };
                    // A listen held across a closed output carries on in the
                    // same audio, and ends where another copy takes its place.
                    let held = self
                        .recorder
                        .held()
                        .map(|held| (held.listen_id, held.asset));
                    let continues = held
                        .filter(|(_, asset)| *asset == copy.asset)
                        .map(|(id, _)| id);
                    if held.is_some() && continues.is_none() {
                        let now = (self.setup.clock.now_ms(), self.setup.timekeeper.mono_ms());
                        self.recorder.close_held(EndReason::Replaced, now);
                    }
                    // Carried on, it is said to begin again once heard.
                    self.register(span, &mut listen, from_ms, continues);
                    return Ok(Opened::Loaded {
                        loaded: Box::new(Loaded {
                            from_count: 0,
                            span,
                            format,
                            duration_ms,
                            from_ms,
                            listen,
                            ended: None,
                            path,
                            facts: copy.facts,
                            arriving,
                            meta,
                        }),
                        began_unsaid: continues.is_some(),
                    });
                }
                // No other copy opens on an output that does not (or was cancelled).
                Err(error) if error.is_output() || error.is_cancelled() => {
                    return Ok(Opened::Failed(error));
                }
                // Fetched for another place in it: what this takes is not here
                // yet, and is fetched first.
                Err(error) if error.is_not_arrived() => {
                    elsewhere = true;
                    retry |= self.take_fetched(&copy).is_some_and(|fetch| fetch.retry);
                }
                Err(error) => {
                    if let Some(fetch) = self.take_fetched(&copy) {
                        library.discard_fetched(&copy);
                        if fetch.retry {
                            return Ok(Opened::Failed(error));
                        }
                        retry = true;
                    }
                    failure = error;
                }
            }
        }
        Ok(if elsewhere {
            Opened::Elsewhere { retry }
        } else if let Some(why) = hub_unreachable {
            Opened::Unavailable(why)
        } else {
            Opened::Failed(failure)
        })
    }

    /// Moves to the entry at `index` from its beginning, playing it if the
    /// player was playing.
    fn go_to(
        &mut self,
        index: usize,
        reason: StartReason,
        server: &ServerStore,
        library: &dyn Catalog,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        let playing = self.status().wants_sound();
        self.current = Some(index);
        self.position_ms = 0;
        self.resume_listen = None;
        self.start_reason = reason;
        if playing {
            self.start(server, library, events)?;
        } else {
            self.display = self.read_display(Some(library));
        }
        save_player_place(server, self.setup.player_id, (self.entry_row(), 0, None))?;
        Ok(())
    }

    /// The command's stored answer, if it was carried out before.
    fn replayed(server: &ServerStore, request: &Request) -> Result<Option<Done>, Error> {
        Ok(server.stored_result(request.command)?.map(|answer| Done {
            answer,
            replayed: true,
            events: Vec::new(),
        }))
    }

    /// Records a transport command's receipt with the player's place.
    fn receipt(
        &self,
        server: &ServerStore,
        request: Request,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<Done, Error> {
        let answer = (request.answer)(self.summary());
        let place = (self.entry_row(), self.position(), self.resume_listen);
        record_command(
            server,
            self.setup.player_id,
            request.command,
            request.method,
            answer.clone(),
            Some(place),
        )?;
        Ok(Done {
            answer,
            replayed: false,
            events: std::mem::take(events),
        })
    }

    /// Takes the library's first listener as the one listening, if there
    /// is none yet: whoever plays is heard as someone.
    fn find_listener(&mut self, server: &ServerStore, library: &dyn Catalog) -> Result<(), Error> {
        if self.listener.is_none() {
            self.listener = library.first_listener()?;
            if let Some(listener) = self.listener {
                set_listener(server, self.setup.player_id, listener)?;
            }
        }
        Ok(())
    }

    /// Replaces the queue with these tracks and plays the one at `start`.
    /// A listen that was open ends as `replaced`.
    pub fn play(
        &mut self,
        request: Request,
        what: PlayTracks,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<Done, Error> {
        self.saying(|player, events| player.play_saying(request, what, server, library, events))
    }

    fn play_saying(
        &mut self,
        request: Request,
        what: PlayTracks,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<Done, Error> {
        let PlayTracks {
            tracks,
            start,
            context,
            actor,
            shuffle,
            known,
        } = what;
        if let Some(done) = Self::replayed(server, &request)? {
            return Ok(done);
        }
        let library = library.ok_or(no_library())?;
        if tracks.is_empty() {
            return Err(Error::Invalid("there is nothing to play"));
        }
        self.sync(server, events);
        if start.is_some_and(|start| start >= tracks.len()) {
            return Err(Error::Invalid("start is past the end of the tracks"));
        }
        if !known && library.unknown_appearance(&tracks)?.is_some() {
            return Err(Error::NotFound("no such track"));
        }
        self.find_listener(server, library)?;
        let shuffled = shuffle.unwrap_or(self.queue.shuffled());
        let mut random = Random::new(&*self.setup.entropy);
        let start = match start {
            Some(start) => start,
            None if shuffled => random.below(tracks.len())?,
            None => 0,
        };
        let entries = self.fresh(server, tracks, context, actor)?;
        let first = entries.get(start).map(|entry| (entry.row, entry.entry_id));
        let write = self
            .queue
            .replace(entries, Some(start), shuffled, &mut random)?;
        self.leave(server, EndReason::Replaced, events);
        let change = Change {
            listener: None,
            command: None,
            expected: None,
            queue: write,
            bump: true,
            repeat: None,
            volume: None,
            place: (first.map(|(row, _)| row), 0, None),
        };
        let answer = match self.commit(server, Some(request), change, first.map(|(_, id)| id))? {
            Wrote::Done { answer, .. } => answer,
            Wrote::Replayed(answer) => {
                return Ok(Done {
                    answer,
                    replayed: true,
                    events: std::mem::take(events),
                });
            }
        };
        self.position_ms = 0;
        self.resume_listen = None;
        self.start_reason = StartReason::UserPick;
        self.failures_in_a_row = 0;
        self.fetched.clear();
        events.push(PlayerEvent::Queue(self.queue_revision));
        self.start(server, library, events)?;
        self.changed(events);
        Ok(Done {
            answer,
            replayed: false,
            events: std::mem::take(events),
        })
    }

    /// Pauses. The listen stays open across a pause of any length.
    pub fn pause(&mut self, request: Request, server: &ServerStore) -> Result<Done, Error> {
        self.saying(|player, events| player.pause_saying(request, server, events))
    }

    fn pause_saying(
        &mut self,
        request: Request,
        server: &ServerStore,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<Done, Error> {
        if let Some(done) = Self::replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server, events);
        self.pause_output(server, events, None)?;
        self.receipt(server, request, events)
    }

    fn pause_output(
        &mut self,
        server: &ServerStore,
        events: &mut Vec<PlayerEvent>,
        expected: Option<Id>,
    ) -> Result<(), Error> {
        match &self.phase {
            Phase::Playing(_) => {
                self.renderer.pause();
                self.take_in(events);
                if expected.is_some_and(|id| {
                    self.phase.active().is_some_and(|a| a.ran_out.is_some())
                        || self.entry().is_none_or(|e| e.entry_id != id)
                }) {
                    self.renderer.play();
                    return Err(Error::Invalid("the source advanced while pausing"));
                }
                // Not if it was paused at the device first.
                if matches!(self.phase, Phase::Playing(_)) {
                    self.recorder.paused();
                    self.phase.pause_playing();
                }
                self.sync(server, events);
                self.changed(events);
            }
            // Nothing plays yet. A fetch under way goes on, and play opens
            // the entry from where it waits.
            Phase::Buffering { .. } => {
                self.phase.pause_playing();
                self.changed(events);
            }
            Phase::Paused(_) | Phase::Stopped => {}
        }
        Ok(())
    }

    /// Plays again after a pause, or after a stop from the entry's
    /// beginning, or after a restart from where the last run left it, as a
    /// new listen that continues the one the restart closed.
    pub fn resume(
        &mut self,
        request: Request,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<Done, Error> {
        self.saying(|player, events| player.resume_saying(request, server, library, events))
    }

    fn resume_saying(
        &mut self,
        request: Request,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<Done, Error> {
        if let Some(done) = Self::replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server, events);
        self.taken_at = None;
        match &self.phase {
            Phase::Playing(_) | Phase::Buffering { .. } => {}
            Phase::Paused(PausedTrack::Loaded(active)) => {
                let span = active.loaded.span;
                // A stale output would stall: it is closed, and opened again.
                if !self.output_closed && self.renderer.stale() {
                    self.close_output(events);
                }
                // Playing from here, a track that cannot be loaded again is
                // opened afresh as play opens any.
                let mut began_unsaid = self.phase.resume_paused();
                let reopening = self.output_closed;
                if reopening {
                    let reopened = self.reopen(server, library, events);
                    if !reopened.inspect_err(|_| self.phase.pause_playing())? {
                        self.changed(events);
                        return self.receipt(server, request, events);
                    }
                    if let Some(a) = self.phase.active_mut() {
                        a.began_unsaid = true;
                    }
                    began_unsaid = true;
                } else if let Err(failure) = self.renderer.check_unchanged(span) {
                    self.fail_track(server, library, &failure, events)
                        .inspect_err(|_| self.phase.pause_playing())?;
                    if failure.is_cancelled() {
                        self.phase.pause_playing();
                    }
                    self.changed(events);
                    return self.receipt(server, request, events);
                }
                self.renderer.play();
                self.progress = self.renderer.progress();
                // Through an output opened again, it is said to begin once
                // it is heard, should that output never play: so too where
                // a pause came before it was.
                if !began_unsaid {
                    events.extend(self.began());
                }
                self.changed(events);
            }
            _ if self.current.is_some() => {
                let library = library.ok_or(no_library())?;
                // Paused before it was fetched, it starts for the reason it
                // was to, or the one a skip or a queue edit gave it since.
                if !matches!(self.phase, Phase::Paused(PausedTrack::Buffering { .. })) {
                    self.start_reason = if self.resume_listen.is_some() {
                        StartReason::Resume
                    } else {
                        StartReason::UserPick
                    };
                }
                self.failures_in_a_row = 0;
                self.start(server, library, events)?;
                self.changed(events);
            }
            _ => {}
        }
        self.receipt(server, request, events)
    }

    /// Stops: the listen ends as `stopped`, and play starts the entry again
    /// from its beginning.
    pub fn stop(&mut self, request: Request, server: &ServerStore) -> Result<Done, Error> {
        self.saying(|player, events| player.stop_saying(request, server, events))
    }

    fn stop_saying(
        &mut self,
        request: Request,
        server: &ServerStore,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<Done, Error> {
        if let Some(done) = Self::replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server, events);
        if !matches!(self.phase, Phase::Stopped) {
            self.leave(server, EndReason::Stopped, events);
            self.phase = Phase::Stopped;
            self.position_ms = 0;
            self.resume_listen = None;
            self.fetched.clear();
            self.changed(events);
        }
        self.receipt(server, request, events)
    }

    /// The library this player played from is no longer this server's to
    /// play: stops, and forgets whose listens it records and what it knew of
    /// the tracks. The queue stays, for a server that is linked to the
    /// library again. A listen of `library` that cannot be saved now is marked
    /// as its own when it is. Returns what changed.
    pub fn leave_library(
        &mut self,
        server: &ServerStore,
        library: Option<Id>,
    ) -> Result<Vec<PlayerEvent>, Error> {
        self.saying(|player, events| {
            player
                .leave_library_saying(server, library, events)
                .map(|()| std::mem::take(events))
        })
    }

    fn leave_library_saying(
        &mut self,
        server: &ServerStore,
        library: Option<Id>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        self.sync(server, events);
        if let Some(library) = library {
            self.recorder.leaves(library);
        }
        self.leave(server, EndReason::Stopped, events);
        self.phase = Phase::Stopped;
        self.position_ms = 0;
        self.resume_listen = None;
        self.fetched.clear();
        self.display = None;
        self.listener = None;
        leave_listener(server, self.setup.player_id, self.entry_row())?;
        self.changed(events);
        Ok(())
    }

    /// Moves the entry named to `position_ms`. A seek that names another
    /// entry than the current one changes nothing, so a late retry cannot
    /// move the wrong track. A track that cannot be moved in, because its
    /// file has changed or cannot be read, ends there, and the player moves
    /// on as it does from any track it cannot play.
    pub fn seek(
        &mut self,
        request: Request,
        entry: Id,
        position_ms: i64,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<Done, Error> {
        self.saying(|player, events| {
            player.seek_saying(request, entry, position_ms, server, library, events)
        })
    }

    fn seek_saying(
        &mut self,
        request: Request,
        entry: Id,
        position_ms: i64,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<Done, Error> {
        if let Some(done) = Self::replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server, events);
        if self
            .entry()
            .is_some_and(|current| current.entry_id == entry)
        {
            self.seek_to(position_ms, EndReason::Jump, server, library, events)?;
            self.changed(events);
        }
        self.receipt(server, request, events)
    }

    /// Plays the loaded track from `position_ms`, as a span that carries on
    /// its listen. A track the output ran on into just before is cut off
    /// for `cut`.
    fn seek_to(
        &mut self,
        position_ms: i64,
        cut: EndReason,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        self.taken_at = None;
        self.seeks += 1;
        let Some(loaded) = self.phase.loaded().cloned() else {
            // Nothing is open to say how long it is, but the library may
            // know.
            let end = self
                .display
                .as_ref()
                .and_then(|track| track.duration_ms)
                .unwrap_or(i64::MAX);
            self.position_ms = position_ms.clamp(0, end.max(0));
            self.fetch_from_here();
            // A listen held while its track is opened afresh moves too.
            self.recorder.seek_held(self.position_ms);
            self.sync(server, events);
            return Ok(());
        };
        let target = position_ms.clamp(0, loaded.duration_ms);
        // A stale output, paused, would never take the seek: it is closed.
        if !self.output_closed && !self.status().wants_sound() && self.renderer.stale() {
            self.close_output(events);
        }
        // With its output closed, the track is loaded again there on play.
        if self.output_closed {
            self.recorder.seek_held(target);
            if let Some(a) = self.phase.active_mut() {
                a.loaded.from_count = 0;
                a.loaded.from_ms = target;
                a.loaded.ended = Some(Played::default());
                a.ran_out = None;
            }
            self.sync(server, events);
            return Ok(());
        }
        // Should the listen have ended by the time it begins, it opens
        // one of its own.
        let mut listen = Started {
            listen_id: new_id(self.setup.clock.now_ms(), &*self.setup.entropy)?,
            ..loaded.listen.clone()
        };
        let span = self.next_span();
        self.recorder.note(cut);
        let to = u64::try_from(target).unwrap_or(0);
        if let Err(failure) = self.renderer.seek(loaded.span, to, span) {
            if failure.is_not_arrived() {
                return self.wait_for_more(&loaded, Some(target), server, library, events);
            }
            return self.fail_track(server, library, &failure, events);
        }
        // The output may have begun the span replaced since the player last
        // took in what it said: this carries on whichever listen that is.
        let continues = self.recorder.listen_of(loaded.span);
        self.register(span, &mut listen, target, continues);
        if let Some(a) = self.phase.active_mut() {
            a.loaded.from_count = 0;
            a.loaded.span = span;
            a.loaded.from_ms = target;
            a.loaded.listen = listen;
            a.loaded.ended = None;
            // The renderer let a track queued after this one go: it is
            // prepared again at once.
            a.prepared = None;
            a.ran_out = None;
        }
        self.sync(server, events);
        self.try_prepare_next(server, library);
        Ok(())
    }

    /// The current entry, waiting for its master, is to play from another place
    /// in it: that is fetched, and no longer the place it was to.
    fn fetch_from_here(&mut self) {
        let Some(fetch) = self
            .phase
            .fetching()
            .filter(|fetch| self.awaits(*fetch) && fetch.position_ms != self.position_ms)
        else {
            return;
        };
        if let Some(entry) = self.entry().cloned() {
            let next = self.ask(&entry, fetch.retry, Some(self.position_ms));
            match &mut self.phase {
                Phase::Buffering { fetching, .. }
                | Phase::Paused(PausedTrack::Buffering { fetching, .. }) => *fetching = Some(next),
                _ => {}
            }
        }
    }

    /// The current entry, loaded, is to play from where nothing of its master
    /// has arrived, at `sought`, or where it stands: it is let go and waited
    /// for as an entry not fetched yet is, at that place and with its listen
    /// carrying on. Paused, it waits until it is played.
    fn wait_for_more(
        &mut self,
        loaded: &Loaded,
        sought: Option<i64>,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        let library = library.ok_or(no_library())?;
        let wants = self.status().wants_sound();
        self.recorder.hold(loaded.span);
        self.renderer.unload();
        self.take_in(events);
        self.position_ms = sought.unwrap_or_else(|| self.position());
        if let Some(sought) = sought {
            self.recorder.seek_held(sought);
        }
        self.phase = Phase::paused_buffering(None, false);
        self.save(server, events);
        self.start_reason = loaded.listen.start_reason;
        // What it continues is the listen held, if any.
        if self.open_listen().is_some() {
            self.resume_listen = None;
        }
        if wants {
            self.start_entry(server, library, events, false)
        } else {
            save_player_place(server, self.setup.player_id, self.waits_at())
        }
    }

    /// Skips from the entry named. A skip that names another entry than
    /// the current one changes nothing, so a retried skip cannot skip
    /// twice. Previous restarts the track when it is more than three
    /// seconds in, and so does a Previous sent again after it restarted.
    pub fn skip(
        &mut self,
        request: Request,
        from: Id,
        direction: Direction,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<Done, Error> {
        self.saying(|player, events| {
            player.skip_saying(request, from, direction, server, library, events)
        })
    }

    fn skip_saying(
        &mut self,
        request: Request,
        from: Id,
        direction: Direction,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<Done, Error> {
        if let Some(done) = Self::replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server, events);
        let on_it = self.entry().is_some_and(|current| current.entry_id == from);
        let command = request.command;
        let mut restarting = false;
        if let (true, Some(index)) = (on_it, self.current) {
            let library = library.ok_or(no_library())?;
            let before = match self.repeat {
                Repeat::All => self.queue.before(index).or_else(|| self.queue.last()),
                Repeat::Off | Repeat::One => self.queue.before(index),
            };
            match (direction, before) {
                (Direction::Next, _) => {
                    self.fetched.clear();
                    self.leave(server, EndReason::Next, events);
                    match self.queue.after(index) {
                        Some(next) => {
                            self.go_to(next, StartReason::UserPick, server, library, events)?;
                        }
                        None if self.repeat == Repeat::All => {
                            self.wrap(StartReason::UserPick, server, library, events)?;
                        }
                        None => {
                            self.phase = Phase::Stopped;
                            self.position_ms = 0;
                        }
                    }
                }
                (Direction::Previous, Some(before))
                    if self.position() <= RESTART_AFTER_MS
                        && !self.restarted.contains(&command) =>
                {
                    self.fetched.clear();
                    self.leave(server, EndReason::Previous, events);
                    self.go_to(before, StartReason::UserPick, server, library, events)?;
                }
                (Direction::Previous, _) => {
                    restarting = true;
                    self.fetched.clear();
                    let cut = EndReason::Previous;
                    let restarted = self.seek_to(0, cut, server, Some(library), events);
                    restarted.inspect_err(|_| self.remember_restart(command))?;
                }
            }
            self.changed(events);
        }
        let done = self.receipt(server, request, events);
        match &done {
            Err(_) if restarting => self.remember_restart(command),
            Err(_) => {}
            Ok(_) => self.restarted.retain(|restarted| *restarted != command),
        }
        done
    }

    /// Remembers a Previous that restarted the track but was not recorded,
    /// forgetting the oldest such past [`RESTARTS_REMEMBERED`].
    fn remember_restart(&mut self, command: Command) {
        if !self.restarted.contains(&command) {
            if self.restarted.len() == RESTARTS_REMEMBERED {
                self.restarted.pop_front();
            }
            self.restarted.push_back(command);
        }
    }

    /// Takes in what the output did and saves the listens when a save is
    /// due; moves on from a track whose audio ran out, or that went with
    /// the output; and prepares what follows. A save that fails does not
    /// stop it, and is not said here: see [`save_failing`](Self::save_failing).
    /// Nor does a failure to move on from a track that ended, which is
    /// logged, its events kept.
    pub fn tick(
        &mut self,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<Vec<PlayerEvent>, Error> {
        self.saying(|player, events| {
            player
                .tick_saying(server, library, events)
                .map(|()| std::mem::take(events))
        })
    }

    fn tick_saying(
        &mut self,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        self.sync(server, events);
        if self.phase.loaded().is_some()
            && self
                .entry()
                .is_some_and(|entry| entry.failed_reason.is_some())
        {
            self.clear_failed(server, events)?;
        }
        if let Phase::Buffering { start_handoff, .. } = &mut self.phase
            && *start_handoff
        {
            // Once: a start that fails leaves the player buffering on
            // nothing, and settling pauses it there for play to try again.
            *start_handoff = false;
            let library = library.ok_or(no_library())?;
            self.find_listener(server, library)?;
            self.start(server, library, events)?;
            self.changed(events);
        } else if let Phase::Paused(PausedTrack::Buffering { start_handoff, .. }) = &mut self.phase
            && *start_handoff
        {
            *start_handoff = false;
            self.display = self.read_display(library);
            self.changed(events);
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(limit) = self.fail_at_position_ms
            && matches!(self.phase, Phase::Playing(_))
            && self.position() >= limit
        {
            return Err(Error::FailPoint);
        }
        if self.progress.lost.is_some()
            && self.phase.loaded().is_some()
            && let Some(lost) = self.renderer.lost()
        {
            self.lose_output(server, &lost, events)?;
            self.changed(events);
            return Ok(());
        }
        // Nothing more of its master is coming: whether the hub has it still is
        // asked again, and the player pauses where it is if it does not answer.
        if self.starved()
            && let Some(loaded) = self.phase.loaded().cloned()
            && self.renderer.cut_off().is_some()
        {
            self.wait_for_more(&loaded, None, server, library, events)?;
            self.changed(events);
            return Ok(());
        }
        let moved_on = match self.phase.active_mut().and_then(|a| a.ran_out.take()) {
            Some((End::Failed(failed), heard)) => {
                self.blame_copy(library);
                self.leave(server, EndReason::Error, events);
                if let Some(entry) = self.entry().map(|entry| entry.entry_id) {
                    events.push(PlayerEvent::Failed {
                        entry,
                        reason: failed,
                    });
                }
                let marked = if heard {
                    Ok(())
                } else {
                    self.mark_failed(server, "unreadable", events)
                };
                marked.and_then(|()| self.advance(false, server, library, events))
            }
            Some((End::Joined { .. }, _)) => {
                // It ran into a track taken out of the queue, which stops.
                self.leave(server, EndReason::Removed, events);
                self.advance(true, server, library, events)
            }
            Some(_) => {
                self.leave(server, EndReason::Finished, events);
                self.advance(true, server, library, events)
            }
            None => Ok(()),
        };
        // A track left with nothing fetched in its place would wait for
        // ever: it pauses there for play to try again, and what the tick
        // did, the listen it closed and the failure, is still said.
        if let Err(error) = moved_on {
            tracing::error!(%error, "could not move on from the track that ended");
            self.pause_if_stranded();
            self.changed(events);
            return Ok(());
        }
        self.reopen_if_stale(server, library, events)?;
        self.close_if_idle(events);
        self.try_prepare_next(server, library);
        let mono = self.setup.timekeeper.mono_ms();
        if matches!(self.phase, Phase::Playing(_))
            && mono - self.last_progress_mono >= PROGRESS_EVERY_MS
            && let Some(entry) = self.entry().map(|entry| entry.entry_id)
        {
            let position_ms = self.position();
            let playing = self.progress_playing();
            // Do not snap a client's carried playhead backward when a
            // coarse-clocked renderer simply has not polled its next step yet.
            let stale = playing
                && self.last_progress_sent == Some((entry, position_ms, true))
                && mono - self.last_progress_mono < 2 * PROGRESS_EVERY_MS;
            if !stale {
                self.push_progress(entry, mono, events);
            }
        }
        Ok(())
    }

    /// Closes the output once the player has wanted no sound for
    /// `close_output_after_ms`, or at once if the output has gone stale.
    /// See "Audio pipeline" in docs/internals/playback.md.
    fn close_if_idle(&mut self, events: &mut Vec<PlayerEvent>) {
        self.note_quiet();
        let Some(since) = self.quiet_since else {
            return;
        };
        let quiet_for = self.setup.timekeeper.mono_ms() - since;
        if !self.output_closed
            && (quiet_for >= self.setup.close_output_after_ms || self.renderer.stale())
        {
            self.close_output(events);
        }
    }

    /// Notes from when the player has wanted no sound, as its status says.
    fn note_quiet(&mut self) {
        if self.status().wants_sound() {
            self.quiet_since = None;
        } else if self.quiet_since.is_none() {
            self.quiet_since = Some(self.setup.timekeeper.mono_ms());
        }
    }

    /// Lets the output go while nothing plays. A track loaded, paused, is
    /// let go with it, but its listen stays open, and play loads it again
    /// where it was: nothing the state says changes.
    fn close_output(&mut self, events: &mut Vec<PlayerEvent>) {
        if self.renderer.close() {
            self.output_closed = true;
            if let Some(a) = self.phase.active_mut() {
                // Before its span's end is taken in.
                self.recorder.hold(a.loaded.span);
                // The renderer let it go with the track; it is prepared
                // again once the output is open.
                a.prepared = None;
            }
        }
        self.take_in(events);
    }

    /// An output told to play that has not asked for a frame since, its
    /// stream gone stale, is closed and opened afresh under the track, once
    /// a play: a second that does no better stalls, and the player waits on
    /// it as on any output lost. See "Audio pipeline" in
    /// docs/internals/playback.md.
    fn reopen_if_stale(
        &mut self,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        let Phase::Playing(a) = &mut self.phase else {
            return Ok(());
        };
        if a.reopened_stale || !self.renderer.stale() {
            return Ok(());
        }
        let output = (
            self.renderer.name(),
            self.renderer.rate(),
            self.renderer.channels(),
        );
        // Before it opens again: should it move on, the next track resets it.
        a.reopened_stale = true;
        self.close_output(events);
        let reopened = self.output_closed
            && self
                .reopen(server, library, events)
                .inspect_err(|_| self.phase.pause_playing())?;
        if reopened {
            self.renderer.play();
        }
        let now = (
            self.renderer.name(),
            self.renderer.rate(),
            self.renderer.channels(),
        );
        if !reopened || now != output {
            self.changed(events);
        }
        Ok(())
    }

    /// Opens the output again under the loaded track, closed under it, and
    /// loads the track where it was, as a span that carries its listen on.
    /// Whether it loaded. An output that cannot be opened leaves the player
    /// waiting on it. A file that cannot be read again, as a master a
    /// satellite kept and has since let go, is not blamed: the entry is
    /// opened afresh from its copies, as play opens any, and its listen
    /// carries on in the same audio. The next track is prepared at the next
    /// tick, so that nothing but the output is opened before it plays.
    fn reopen(
        &mut self,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<bool, Error> {
        let Some(loaded) = self.phase.loaded().cloned() else {
            return Ok(false);
        };
        let from_ms = self.position();
        if let Some(entry) = self.entry() {
            self.renderer.set_replay_gain(gain_for(entry));
        }
        // Should no listen have begun yet, it opens one of its own.
        let mut listen = Started {
            listen_id: new_id(self.setup.clock.now_ms(), &*self.setup.entropy)?,
            ..loaded.listen.clone()
        };
        let span = self.next_span();
        let start = u64::try_from(from_ms).unwrap_or(0);
        self.output_closed = false;
        let opened = match &loaded.arriving {
            Some(arriving) => {
                self.renderer
                    .load_arriving(&loaded.path, arriving, &loaded.meta, start, span)
            }
            None => self
                .renderer
                .load(&loaded.path, loaded.facts, &loaded.meta, start, span),
        };
        match opened {
            Ok(_) => {}
            Err(failure) if failure.is_cancelled() => {
                self.output_closed = true;
                self.phase.pause_playing();
                return Ok(false);
            }
            Err(failure) if failure.is_output() => {
                self.lose_output(server, &failure, events)?;
                return Ok(false);
            }
            // Gone, as a master a satellite kept and has let go is, or still
            // arriving where it is to play from: the entry is opened afresh. A
            // file changed is never played under the listen of the one it
            // replaced.
            Err(failure) if failure.reason == "missing" || failure.is_not_arrived() => {
                self.position_ms = from_ms;
                self.phase = Phase::buffering(None);
                let library = library.ok_or(no_library())?;
                self.start_reason = loaded.listen.start_reason;
                // What it continues is the listen held, if any.
                if self.open_listen().is_some() {
                    self.resume_listen = None;
                }
                self.start_entry(server, library, events, false)?;
                return Ok(false);
            }
            Err(failure) => {
                self.fail_track(server, library, &failure, events)?;
                return Ok(false);
            }
        }
        let continues = self.open_listen();
        self.register(span, &mut listen, from_ms, continues);
        if let Some(cur) = self.phase.loaded_mut() {
            *cur = Loaded {
                from_count: 0,
                span,
                from_ms,
                listen,
                ended: None,
                ..loaded
            };
        }
        self.output_failing = None;
        self.clear_failed(server, events)?;
        Ok(true)
    }

    /// Clears a prior failure on the current entry once it plays, here and
    /// in the store, and says the queue changed.
    fn clear_failed(
        &mut self,
        server: &ServerStore,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        let player_id = self.setup.player_id;
        let Some(entry) = self.entry_mut() else {
            return Ok(());
        };
        if entry.failed_reason.is_none() {
            return Ok(());
        }
        clear_failed(server, player_id, entry.row)?;
        entry.failed_reason = None;
        events.push(PlayerEvent::Queue(self.queue_revision));
        Ok(())
    }

    /// Marks the current entry with why it could not be played, here and
    /// in the store, and says the queue changed.
    fn mark_failed(
        &mut self,
        server: &ServerStore,
        reason: &str,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        let player_id = self.setup.player_id;
        let Some(entry) = self.entry_mut() else {
            return Ok(());
        };
        mark_failed(server, player_id, entry.row, reason.to_owned())?;
        entry.failed_reason = Some(reason.to_owned());
        events.push(PlayerEvent::Queue(self.queue_revision));
        Ok(())
    }

    /// The output went away or could not be opened: no track is to blame,
    /// so none is marked and the player does not move on. It waits, paused where it
    /// is, and says why until a track opens on the output again.
    fn output_failed(&mut self, failure: &RenderError, events: &mut Vec<PlayerEvent>) {
        self.phase = Phase::Paused(PausedTrack::Idle);
        let since_ms = self
            .output_failing
            .as_ref()
            .map_or_else(|| self.setup.clock.now_ms(), |failing| failing.since_ms);
        self.output_failing = Some(OutputFailing {
            since_ms,
            detail: failure.message.clone(),
            reason: failure.fault.as_ref().map(|fault| fault.reason),
            source: failure
                .fault
                .as_ref()
                .and_then(|fault| fault.source.clone()),
        });
        if let Some(entry) = self.entry().map(|entry| entry.entry_id) {
            events.push(PlayerEvent::Failed {
                entry,
                reason: failure.to_string(),
            });
        }
    }

    /// The output went away, or stopped answering, with a track in hand:
    /// the listen ends there, and the player waits, paused at that place.
    /// Play opens the output again and continues the listen, as a resume
    /// after a restart does.
    fn lose_output(
        &mut self,
        server: &ServerStore,
        failure: &RenderError,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        self.leave(server, EndReason::OutputLost, events);
        self.output_failed(failure, events);
        save_player_place(server, self.setup.player_id, self.waits_at())
    }

    /// Says which copy the track in hand was played from, as it is found that
    /// it cannot be played on.
    fn blame_copy(&self, library: Option<&dyn Catalog>) {
        if let (Some(loaded), Some(library)) = (self.phase.loaded(), library) {
            library.could_not_play(loaded.listen.source_item, loaded.listen.source_revision);
        }
    }

    /// The track in hand cannot be played on: what it played is counted
    /// and its listen ends as an error, the entry is marked with why, and
    /// the player moves on. Where the output is what failed, the track is
    /// not to blame, and the player waits on it instead.
    fn fail_track(
        &mut self,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        failure: &RenderError,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        if failure.is_cancelled() {
            // Cancelled before changing transport (e.g. UPnP file check on
            // seek): preserve the current Playing/Paused phase so the
            // cancelling command (`pause`, `stop`, `clear`) acts on real state.
            return Ok(());
        }
        if failure.is_output() {
            return self.lose_output(server, failure, events);
        }
        if failure.reason == "unreadable" {
            self.blame_copy(library);
        }
        self.leave(server, EndReason::Error, events);
        if let Some(entry) = self.entry().map(|entry| entry.entry_id) {
            events.push(PlayerEvent::Failed {
                entry,
                reason: failure.to_string(),
            });
            self.mark_failed(server, failure.reason, events)?;
        }
        self.advance(false, server, library, events)
    }

    /// Moves on from a track that ended, played to its end (`finished`)
    /// or not: to the same entry again with repeat one, to the next in play
    /// order, round to the first with repeat all, or to a stop at the end.
    fn advance(
        &mut self,
        finished: bool,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        // A track that failed is not played again, whatever repeat says.
        let next = if finished {
            self.following()
        } else {
            self.current.and_then(|index| self.queue.after(index))
        };
        match (next, library) {
            (Some(next), Some(library)) => {
                let reason = self.follows_by(next);
                self.go_to(next, reason, server, library, events)?;
            }
            // A failed entry goes round only to another, never to itself.
            (None, Some(library))
                if self.current.is_some()
                    && self.repeat == Repeat::All
                    && (finished || self.queue.len() > 1) =>
            {
                self.wrap(StartReason::AutoAdvance, server, library, events)?;
            }
            _ => {
                self.phase = Phase::Stopped;
                self.position_ms = 0;
                self.resume_listen = None;
                save_player_place(server, self.setup.player_id, (self.entry_row(), 0, None))?;
            }
        }
        self.changed(events);
        Ok(())
    }

    /// The entry that plays when the current one ends by itself: the same
    /// again with repeat one, the next in play order, or with repeat all
    /// the first again. At the end of a shuffled queue repeat all needs a
    /// new order first, so nothing follows yet, and `advance` writes one.
    fn following(&self) -> Option<usize> {
        let index = self.current?;
        match self.repeat {
            Repeat::One => Some(index),
            Repeat::All => self.queue.after(index).or_else(|| {
                (!self.queue.shuffled())
                    .then(|| self.queue.first())
                    .flatten()
            }),
            Repeat::Off => self.queue.after(index),
        }
    }

    /// Why the entry at `next` starts when the current one ends into it:
    /// again, with repeat one.
    fn follows_by(&self, next: usize) -> StartReason {
        if self.repeat == Repeat::One && self.current == Some(next) {
            StartReason::Repeat
        } else {
            StartReason::AutoAdvance
        }
    }

    /// Lets the entry prepared to follow the current one go, if an edit has
    /// changed what follows: the next tick prepares what follows now. It is
    /// kept while the same entry still follows for the same reason (for any,
    /// where it was not opened), so that an edit elsewhere costs no join nor
    /// a lookahead that failed tried again, and where the output has run into
    /// it already, when the join takes it wherever it is.
    fn forget_prepared(&mut self) {
        let Some(prepared) = self.phase.active().and_then(|a| a.prepared.as_ref()) else {
            return;
        };
        let decided = prepared
            .loaded
            .as_ref()
            .map(|loaded| loaded.listen.start_reason);
        let follows = self.following().and_then(|index| {
            let entry = self.queue.get(index)?.entry_id;
            Some((entry, self.follows_by(index)))
        });
        if follows.is_some_and(|(entry, reason)| {
            entry == prepared.entry_id && decided.is_none_or(|decided| decided == reason)
        }) {
            return;
        }
        if self.renderer.cancel_next()
            && let Some(a) = self.phase.active_mut()
        {
            a.prepared = None;
        }
    }

    /// Best-effort wrapper around [`Self::prepare_next`] so a lookahead
    /// error never aborts or suppresses events for an already-playing
    /// track. The entry that could not be prepared is not tried again at
    /// every tick: it loads at its turn, as one declined does.
    fn try_prepare_next(&mut self, server: &ServerStore, library: Option<&dyn Catalog>) {
        if let Err(error) = self.prepare_next(server, library) {
            tracing::warn!(%error, "could not prepare next track for gapless transition");
            let next = self.following().and_then(|index| self.queue.get(index));
            if let (Some(entry_id), Some(a)) = (next.map(|e| e.entry_id), self.phase.active_mut()) {
                a.prepared = Some(Prepared {
                    entry_id,
                    loaded: None,
                    display: None,
                });
            }
        }
    }

    /// Opens the entry that follows, to be joined to the current one, as
    /// soon as there is a current one and nothing is prepared. Opened means
    /// its copy is chosen and held from now to its end, and what its listen
    /// records, its start reason and the shuffle among it, is decided now.
    fn prepare_next(
        &mut self,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<(), Error> {
        let Some(library) = library else {
            return Ok(());
        };
        // A track whose output was closed is joined to once it is open.
        if self.output_closed
            || !self
                .phase
                .active()
                .is_some_and(|a| a.prepared.is_none() && a.ran_out.is_none())
        {
            return Ok(());
        }
        let Some((entry, reason)) = self.following().and_then(|index| {
            let entry = self.queue.get(index)?.clone();
            Some((entry, self.follows_by(index)))
        }) else {
            // Nothing follows: a fetch for what did is let go.
            if let Some(a) = self.phase.active_mut() {
                a.fetching_next = None;
            }
            return Ok(());
        };
        // Its master is being fetched: it is asked for once. One fetched
        // for an entry that no longer follows is let go.
        match self.phase.active().and_then(|a| a.fetching_next) {
            Some(fetch) if fetch.entry == entry.entry_id => return Ok(()),
            Some(_) => {
                if let Some(a) = self.phase.active_mut() {
                    a.fetching_next = None;
                }
            }
            None => {}
        }
        let roots = roots(server)?;
        let mut copies = match library.copies(entry.appearance, self.setup.server_id) {
            Ok(copies) => copies,
            Err(Error::HubUnreachable(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        if !copies.iter().any(|copy| copy.path(&roots).is_some()) {
            drop(copies.splice(0..0, self.fetched_copy(entry.appearance)));
        }
        if copies.iter().any(Copy::is_elsewhere)
            && copies.iter().all(|copy| copy.path(&roots).is_none())
        {
            // Fetched once the current track is heard, and joined then.
            let fetch = self.ask(&entry, false, None);
            if let Some(a) = self.phase.active_mut() {
                a.fetching_next = Some(fetch);
            }
            return Ok(());
        }
        let display = library.track(entry.appearance)?;
        self.renderer.set_replay_gain(gain_for(&entry));
        let (mut opened, mut declined) = (None, false);
        let mut retry = false;
        for copy in &copies {
            let Some(path) = copy.path(&roots) else {
                continue;
            };
            let listen = self.facts(&entry, copy, reason)?;
            let span = self.next_span();
            let meta = meta(display.as_ref(), copy, &path);
            let arriving = copy.arriving().cloned();
            let queued = match &arriving {
                Some(arriving) => self
                    .renderer
                    .queue_next_arriving(&path, arriving, &meta, span),
                None => self.renderer.queue_next(&path, copy.facts, &meta, span),
            };
            match queued {
                Ok(Some(format)) => {
                    self.take_fetched(copy);
                    let duration_ms = duration_of(copy, &format);
                    let mut listen = Started {
                        track_duration_ms: duration_ms,
                        ..listen
                    };
                    self.register(span, &mut listen, 0, None);
                    opened = Some(Loaded {
                        from_count: 0,
                        span,
                        format,
                        duration_ms,
                        from_ms: 0,
                        listen,
                        ended: None,
                        path,
                        facts: copy.facts,
                        arriving,
                        meta,
                    });
                    break;
                }
                // It cannot be joined: it loads when its turn comes.
                Ok(None) => {
                    declined = true;
                    break;
                }
                // Its turn tries every copy again and marks the entry.
                Err(error) if error.is_output() || error.is_cancelled() => {
                    declined = true;
                    break;
                }
                Err(error) if error.is_not_arrived() => {
                    retry |= self.take_fetched(copy).is_some_and(|fetch| fetch.retry);
                }
                Err(_) => {
                    // Keep a failed replacement for open(), which can mark the entry.
                    if self
                        .fetched
                        .iter()
                        .any(|(fetch, kept)| fetch.retry && kept == copy)
                    {
                        declined = true;
                        break;
                    }
                    if self.take_fetched(copy).is_some() {
                        library.discard_fetched(copy);
                        retry = true;
                    }
                }
            }
        }
        // What was here is gone, as a copy fetched and since let go of is,
        // and the hub has it: it is fetched, to be joined.
        if opened.is_none() && !declined && copies.iter().any(Copy::is_elsewhere) {
            let fetch = self.ask(&entry, retry, None);
            if let Some(a) = self.phase.active_mut() {
                a.fetching_next = Some(fetch);
            }
            return Ok(());
        }
        if let Some(a) = self.phase.active_mut() {
            a.prepared = Some(Prepared {
                entry_id: entry.entry_id,
                loaded: opened,
                display,
            });
        }
        Ok(())
    }

    /// Sets the player's own volume, 0 to 1, and whether it is muted; either
    /// left out stays as it is. See "Queue and session" in
    /// docs/internals/playback.md.
    pub fn set_volume(
        &mut self,
        request: Request,
        volume: Option<f64>,
        muted: Option<bool>,
        server: &ServerStore,
    ) -> Result<Done, Error> {
        let settings = Settings {
            volume,
            muted,
            ..Settings::default()
        };
        self.set(request, settings, server)
    }

    /// The master the player waits for, if any, to be fetched off the
    /// player and handed back with [`fetched`](Self::fetched): the current
    /// entry's while it buffers, and otherwise the next entry's once the
    /// current one is heard, so the first track's pull is never slowed by
    /// the second's.
    pub fn wanted(&self) -> Option<Fetch> {
        match &self.phase {
            Phase::Buffering { fetching, .. } => fetching.filter(|fetch| self.awaits(*fetch)),
            Phase::Playing(a) if self.heard() => a.fetching_next,
            _ => None,
        }
    }

    /// Whether the current entry waits for its master, to play or paused
    /// before it could.
    fn waits_for_master(&self) -> bool {
        matches!(
            self.phase,
            Phase::Buffering { .. } | Phase::Paused(PausedTrack::Buffering { .. })
        )
    }

    /// Whether the player still waits for `fetch`, playing or paused.
    pub fn awaits(&self, fetch: Fetch) -> bool {
        let current = self
            .phase
            .fetching()
            .filter(|_| self.waits_for_master())
            .filter(|fetching| self.entry().is_some_and(|on| on.entry_id == fetching.entry));
        let next = self.phase.active().and_then(|a| a.fetching_next);
        current == Some(fetch) || next == Some(fetch)
    }

    /// The tracks whose masters the player waits for, and reads nothing of yet.
    pub fn awaited(&self) -> Vec<Id> {
        let current = self
            .current_appearance()
            .filter(|_| self.waits_for_master());
        let next = self
            .phase
            .active()
            .and_then(|a| a.fetching_next)
            .map(|fetch| fetch.appearance);
        current.into_iter().chain(next).collect()
    }

    /// Whether the output has handed over any of the loaded track.
    fn heard(&self) -> bool {
        self.phase.loaded().is_some_and(|loaded| {
            self.progress.span == loaded.span && self.progress.played.is_nonzero()
        })
    }

    /// A fetch that [`wanted`](Self::wanted) asked for is done, with the
    /// copy fetched, or failed for the reason given. A copy fetched is kept
    /// for its track, and the entry waiting for it plays: from
    /// where it waits if it is the current one, or joined to it if it is
    /// the next. A failure counts only for the attempt that asked: the
    /// current entry is then marked and the player moves on, and a next one
    /// is fetched again when its turn comes.
    pub fn fetched(
        &mut self,
        fetch: Fetch,
        outcome: Result<Copy, String>,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<Vec<PlayerEvent>, Error> {
        self.saying(|player, events| {
            player
                .fetched_saying(fetch, outcome, server, library, events)
                .map(|()| std::mem::take(events))
        })
    }

    fn fetched_saying(
        &mut self,
        fetch: Fetch,
        outcome: Result<Copy, String>,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        self.sync(server, events);
        let current = self.entry().map(|entry| entry.appearance);
        let waiting = matches!(self.phase, Phase::Buffering { .. })
            && match &outcome {
                Ok(_) => current == Some(fetch.appearance),
                Err(_) => self.phase.fetching() == Some(fetch),
            };
        let next = self.following().and_then(|index| self.queue.get(index));
        let joins = self.phase.active().is_some_and(|a| a.prepared.is_none())
            && next.is_some_and(|next| next.appearance == fetch.appearance);
        // A failure is for the entry that asked, not another of its track.
        let next_asked = joins && next.is_some_and(|next| next.entry_id == fetch.entry);
        // A copy fetched answers whatever asked for its track; a failure only
        // the attempt that asked.
        let asked_next = self.phase.active().and_then(|a| a.fetching_next) == Some(fetch);
        // Still arriving, for a track left since it was fetched: kept, it would
        // go on arriving for nothing.
        let left = !(waiting || joins || self.awaits(fetch));
        if outcome
            .as_ref()
            .is_ok_and(|copy| left && copy.arriving().is_some())
        {
            return Ok(());
        }
        if let Some(a) = self.phase.active_mut()
            && (asked_next
                || (outcome.is_ok()
                    && a.fetching_next
                        .is_some_and(|asked| asked.appearance == fetch.appearance)))
        {
            a.fetching_next = None;
        }
        if waiting && library.is_none() {
            return Err(no_library());
        }
        match outcome {
            Ok(copy) => self.keep_fetched(fetch, copy),
            Err(why) if waiting => {
                if let Phase::Buffering { unfetched, .. } = &mut self.phase {
                    *unfetched = Some((fetch.entry, why));
                }
            }
            // Fetched again when its turn comes.
            Err(_) if next_asked && asked_next => {
                if let Some(a) = self.phase.active_mut() {
                    a.prepared = Some(Prepared {
                        entry_id: fetch.entry,
                        loaded: None,
                        display: None,
                    });
                }
                return Ok(());
            }
            Err(_) => return Ok(()),
        }
        if waiting {
            let library = library.ok_or(no_library())?;
            if let Phase::Buffering { fetching, .. } = &mut self.phase {
                *fetching = None;
            }
            let started = self.start(server, library, events);
            if let Phase::Buffering { unfetched, .. } = &mut self.phase {
                *unfetched = None;
            }
            if let Err(error) = started {
                // Paused where it waits, not buffering for nothing — preserving
                // any track already loaded into the renderer.
                self.phase.pause_playing();
                self.changed(events);
                return Err(error);
            }
            // Where it is now, should it go down before a frame is heard:
            // another entry, if this one could not be fetched.
            save_player_place(server, self.setup.player_id, self.waits_at())?;
            self.changed(events);
        } else if joins {
            self.try_prepare_next(server, library);
        }
        Ok(())
    }

    /// A fetch asked for by [`wanted`](Self::wanted) failed because the hub
    /// did not answer. Unlike [`fetched`](Self::fetched) with an error, no
    /// track is blamed: a buffering entry pauses where it is without being
    /// marked failed, and a prefetched next entry is tried again when its
    /// turn comes.
    pub fn fetched_unreachable(
        &mut self,
        fetch: Fetch,
        why: String,
        server: &ServerStore,
    ) -> Result<Vec<PlayerEvent>, Error> {
        self.saying(|player, events| {
            player
                .fetched_unreachable_saying(fetch, why, server, events)
                .map(|()| std::mem::take(events))
        })
    }

    fn fetched_unreachable_saying(
        &mut self,
        fetch: Fetch,
        why: String,
        server: &ServerStore,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<(), Error> {
        self.sync(server, events);
        let waiting =
            matches!(self.phase, Phase::Buffering { .. }) && self.phase.fetching() == Some(fetch);
        let next = self.following().and_then(|index| self.queue.get(index));
        let next_asked = self.phase.active().is_some_and(|a| a.prepared.is_none())
            && next.is_some_and(|next| next.entry_id == fetch.entry);
        let asked_next = self.phase.active().and_then(|a| a.fetching_next) == Some(fetch);
        if asked_next && let Some(a) = self.phase.active_mut() {
            a.fetching_next = None;
        }
        if waiting {
            events.push(PlayerEvent::Failed {
                entry: fetch.entry,
                reason: why,
            });
            self.phase = Phase::paused_buffering(None, false);
            save_player_place(server, self.setup.player_id, self.waits_at())?;
            self.changed(events);
        } else if next_asked
            && asked_next
            && let Some(a) = self.phase.active_mut()
        {
            a.prepared = Some(Prepared {
                entry_id: fetch.entry,
                loaded: None,
                display: None,
            });
        }
        Ok(())
    }

    /// The copy fetched for an appearance, if one is kept.
    fn fetched_copy(&self, appearance: Id) -> Vec<Copy> {
        self.fetched
            .iter()
            .filter(|(fetch, _)| fetch.appearance == appearance)
            .map(|(_, copy)| copy.clone())
            .collect()
    }

    /// Keeps a copy fetched, with the few fetched last, for its track to
    /// open while the hub does not answer.
    fn keep_fetched(&mut self, fetch: Fetch, copy: Copy) {
        const KEPT: usize = 4;
        self.forget_fetched_appearance(fetch.appearance);
        if self.fetched.len() >= KEPT {
            self.fetched.remove(0);
        }
        self.fetched.push((fetch, copy));
    }

    /// Takes the request that supplied this copy, if the player kept it.
    fn take_fetched(&mut self, copy: &Copy) -> Option<Fetch> {
        let at = self.fetched.iter().position(|(_, kept)| kept == copy)?;
        Some(self.fetched.remove(at).0)
    }

    /// Consumes any one-shot fetched copy kept for `appearance` once opened.
    fn forget_fetched_appearance(&mut self, appearance: Id) {
        self.fetched
            .retain(|(fetch, _)| fetch.appearance != appearance);
    }

    /// A fetch of the master `entry` plays, as an attempt of its own: to play
    /// from `at`, or after the current entry, from its beginning.
    fn ask(&mut self, entry: &Entry, retry: bool, at: Option<i64>) -> Fetch {
        self.attempts += 1;
        Fetch {
            entry: entry.entry_id,
            appearance: entry.appearance,
            attempt: self.attempts,
            retry,
            position_ms: at.unwrap_or(0).max(0),
            next: at.is_none(),
        }
    }

    /// Stops for a clean shutdown: the open listen ends as `shutdown` and is
    /// what a resume after the restart continues, and the position is
    /// saved. The output is let go. Whether the listens were saved is
    /// [`save_failing`](Self::save_failing).
    pub fn shutdown(&mut self, server: &ServerStore) -> Result<Vec<PlayerEvent>, Error> {
        let mut events = Vec::new();
        self.sync(server, &mut events);
        self.renderer.pause();
        if let Some((id, (_, mono))) = self
            .taken_at
            .filter(|(id, _)| Some(*id) == self.open_listen())
        {
            save_handoff_pause(server, id, mono)?;
        }
        self.leave(server, EndReason::Shutdown, &mut events);
        if self.current.is_some() {
            self.phase = Phase::Paused(PausedTrack::Idle);
            save_player_place(server, self.setup.player_id, self.waits_at())?;
        }
        Ok(events)
    }
}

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
use crate::move_store::forget_player_takes;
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
/// How far past its length a track plays before that is taken to be wrong, and
/// not the rounding of its last frames.
const OUTLASTS_MS: i64 = 500;

/// Previous restarts the track when it is further in than this, and goes
/// back an entry otherwise.
const RESTART_AFTER_MS: i64 = 3_000;

/// Restarts waiting on their receipts that the player remembers, the oldest
/// forgotten first.
pub(crate) const RESTARTS_REMEMBERED: usize = 64;

/// Consecutive entries ending in error before automatic playback stops.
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

/// What to do after an entry finishes or fails.
enum Advance {
    Play(usize),
    Wrap,
    Stop,
}

/// Terminal outcome left on the active track (including a gaplessly joined
/// track) when `leave_with` unloads the renderer.
enum LeftRunOut {
    None,
    Drained {
        heard: bool,
    },
    Failed {
        message: String,
        heard: bool,
        copy: Option<(Id, i64)>,
    },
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
    pub repeat: Repeat,
    /// The output: its name, rate and channels.
    pub output: (String, u32, u32),
    /// How the output plays.
    pub output_mode: OutputMode,
    /// What is wrong with the output, while something is.
    pub output_failing: Option<OutputFailing>,
    /// The player's own volume, 0 to 1.
    pub volume: f64,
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
        entry: Id,
        /// Where in it.
        position_ms: i64,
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
    pub events: Vec<PlayerEvent>,
}

/// File and listen identity of a loaded track, kept while loaded in the
/// renderer or held across a closed output.
#[derive(Debug, Clone)]
struct TrackCopy {
    path: PathBuf,
    facts: FileFacts,
    /// The master the file is read from as it arrives, where it did when it
    /// was opened.
    arriving: Option<Arc<Arriving>>,
    meta: TrackMeta,
    format: Format,
    duration_ms: i64,
    /// What a listen of it records, decided as it was loaded or prepared.
    listen: Started,
}

/// A track that is loaded in the renderer.
#[derive(Debug, Clone)]
struct Loaded {
    /// The span playing it.
    span: u64,
    copy: TrackCopy,
    /// Playhead and raw count at the start of this span or its last remote seek.
    from_ms: i64,
    from_count: u64,
    /// The span's rendered audio, once it has ended.
    ended: Option<Played>,
}

/// State of the entry following an active track for gapless transition.
#[derive(Debug, Clone)]
enum NextTrack {
    None,
    Fetching(Fetch),
    /// Also the copy fetched for it, where it was prepared from one.
    Loaded(
        Id,
        Box<Loaded>,
        Option<TrackDisplay>,
        Option<Box<(Fetch, Copy)>>,
    ),
    Declined(Id),
}

impl NextTrack {
    fn fetching(&self) -> Option<Fetch> {
        match self {
            Self::Fetching(fetch) => Some(*fetch),
            _ => None,
        }
    }

    fn is_prepared(&self) -> bool {
        matches!(self, Self::Loaded(..) | Self::Declined(_))
    }
}

/// Active track state held only while loaded in an open, healthy renderer.
#[derive(Debug, Clone)]
struct ActiveTrack {
    loaded: Loaded,
    next: NextTrack,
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

impl ActiveTrack {
    fn new(loaded: Loaded, next: NextTrack, reopened_stale: bool, began_unsaid: bool) -> Box<Self> {
        Box::new(Self {
            loaded,
            next,
            reopened_stale,
            began_unsaid,
            ran_out: None,
        })
    }
}

/// Output stream openness when no track is loaded or held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputStream {
    /// Never opened, idle-closed, or lost.
    Closed,
    /// Still open from a prior track; `Some(mono)` tracks monotonic idle time
    /// while stopped or paused and is `None` while buffering.
    Open(Option<i64>),
}

/// What a buffering or paused-waiting entry is waiting on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Starting,
    Fetching(Fetch),
    Handoff,
}

/// Sub-state of an unloaded player (no track loaded in renderer or held).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleMode {
    Stopped,
    /// Paused idle (`None`), or paused while waiting on a master or handoff load (`Some`).
    Paused(Option<(StartReason, Wait)>),
    Buffering(StartReason, Wait),
}

/// Why a held paused track is being reopened.
#[derive(Debug, Clone, Copy)]
enum Reopen {
    Resume,
    Stale { began_unsaid: bool },
}

/// State held when no track is loaded in the renderer or held across a closed output.
#[derive(Debug)]
struct Unloaded {
    position_ms: i64,
    output: OutputStream,
    /// Active output problem until a track opens on the output again.
    failing: Option<OutputFailing>,
    mode: IdleMode,
}

/// Explicit playback lifecycle state machine.
///
/// Consolidates playback status, active/held tracks, gapless lookahead,
/// buffering/handoff waits, unloaded position, pending start reason, output
/// openness/idle-close timer, and output-problem state so illegal combinations
/// cannot be constructed.
#[derive(Debug)]
enum Phase {
    /// Playing a track in an open, healthy renderer.
    Playing(Box<ActiveTrack>),
    /// Paused with a track loaded in the open, healthy renderer (`quiet_since` mono ms).
    PausedLoaded(Box<ActiveTrack>, i64),
    /// Paused with the output closed under a track whose listen stays held open
    /// (`position_ms`, and any in-flight lookahead fetch kept alive across the pause).
    PausedHeld(Box<TrackCopy>, i64, Option<Fetch>),
    /// No track loaded or held (stopped, paused idle/waiting, or buffering).
    Unloaded(Unloaded),
}

impl Phase {
    fn closed(position_ms: i64, mode: IdleMode) -> Self {
        Self::Unloaded(Unloaded {
            position_ms,
            output: OutputStream::Closed,
            failing: None,
            mode,
        })
    }

    fn take(&mut self) -> Self {
        std::mem::replace(self, Self::closed(0, IdleMode::Stopped))
    }

    fn into_output(self) -> (OutputStream, Option<OutputFailing>) {
        match self {
            Self::Playing(_) => (OutputStream::Open(None), None),
            Self::PausedLoaded(_, quiet_since) => (OutputStream::Open(Some(quiet_since)), None),
            Self::PausedHeld(..) => (OutputStream::Closed, None),
            Self::Unloaded(u) => (u.output, u.failing),
        }
    }

    fn status(&self) -> Status {
        match self {
            Self::Playing(_) => Status::Playing,
            Self::PausedLoaded(..) | Self::PausedHeld(..) => Status::Paused,
            Self::Unloaded(u) => match u.mode {
                IdleMode::Stopped => Status::Stopped,
                IdleMode::Paused(_) => Status::Paused,
                IdleMode::Buffering(..) => Status::Buffering,
            },
        }
    }

    fn active(&self) -> Option<&ActiveTrack> {
        match self {
            Self::Playing(a) | Self::PausedLoaded(a, _) => Some(a),
            _ => None,
        }
    }

    fn active_mut(&mut self) -> Option<&mut ActiveTrack> {
        match self {
            Self::Playing(a) | Self::PausedLoaded(a, _) => Some(a),
            _ => None,
        }
    }

    fn loaded(&self) -> Option<&Loaded> {
        self.active().map(|a| &a.loaded)
    }

    fn track_copy(&self) -> Option<&TrackCopy> {
        match self {
            Self::Playing(a) | Self::PausedLoaded(a, _) => Some(&a.loaded.copy),
            Self::PausedHeld(copy, ..) => Some(copy),
            Self::Unloaded(_) => None,
        }
    }

    fn fetching(&self) -> Option<Fetch> {
        let Self::Unloaded(u) = self else { return None };
        match u.mode {
            IdleMode::Buffering(_, Wait::Fetching(f))
            | IdleMode::Paused(Some((_, Wait::Fetching(f)))) => Some(f),
            _ => None,
        }
    }

    fn next_fetching(&self) -> Option<Fetch> {
        match self {
            Self::Playing(a) | Self::PausedLoaded(a, _) => a.next.fetching(),
            Self::PausedHeld(_, _, fetch) => *fetch,
            Self::Unloaded(_) => None,
        }
    }

    fn clear_next_fetching(&mut self) {
        match self {
            Self::Playing(a) | Self::PausedLoaded(a, _) => a.next = NextTrack::None,
            Self::PausedHeld(_, _, fetch) => *fetch = None,
            Self::Unloaded(_) => {}
        }
    }

    fn output_failing(&self) -> Option<&OutputFailing> {
        match self {
            Self::Unloaded(u) => u.failing.as_ref(),
            _ => None,
        }
    }

    fn set_unloaded_position(&mut self, pos: i64) {
        match self {
            Self::Unloaded(u) => u.position_ms = pos,
            Self::PausedHeld(_, held_pos, _) => *held_pos = pos,
            Self::Playing(_) | Self::PausedLoaded(..) => {}
        }
    }

    fn unload(&mut self, position_ms: i64, mode: IdleMode, mono: i64) {
        let (mut output, failing) = self.take().into_output();
        if let OutputStream::Open(quiet) = &mut output {
            *quiet = (!matches!(mode, IdleMode::Buffering(..))).then(|| quiet.unwrap_or(mono));
        }
        *self = Self::Unloaded(Unloaded {
            position_ms,
            output,
            failing,
            mode,
        });
    }

    fn mark_output_opened(&mut self, mono: i64) {
        if let Self::Unloaded(u) = self
            && u.output == OutputStream::Closed
        {
            u.output =
                OutputStream::Open((!matches!(u.mode, IdleMode::Buffering(..))).then_some(mono));
        }
    }

    fn pause_playing(&mut self, mono: i64) {
        *self = match self.take() {
            Self::Playing(track) => Self::PausedLoaded(track, mono),
            Self::Unloaded(mut u) => {
                if let IdleMode::Buffering(reason, wait) = u.mode {
                    u.mode = IdleMode::Paused(Some((reason, wait)));
                    if let OutputStream::Open(quiet) = &mut u.output {
                        quiet.get_or_insert(mono);
                    }
                }
                Self::Unloaded(u)
            }
            other => other,
        };
    }

    fn resume_loaded(&mut self) -> bool {
        match self.take() {
            Self::PausedLoaded(mut track, _) => {
                track.reopened_stale = false;
                let unsaid = track.began_unsaid;
                *self = Self::Playing(track);
                unsaid
            }
            other => {
                *self = other;
                false
            }
        }
    }

    fn leave_track(&mut self, position_ms: i64) {
        let mode = match self {
            Self::Playing(_) => IdleMode::Buffering(StartReason::UserPick, Wait::Starting),
            Self::Unloaded(u) => match u.mode {
                IdleMode::Buffering(r, _) => IdleMode::Buffering(r, Wait::Starting),
                IdleMode::Stopped => IdleMode::Stopped,
                IdleMode::Paused(_) => IdleMode::Paused(None),
            },
            Self::PausedLoaded(..) | Self::PausedHeld(..) => IdleMode::Paused(None),
        };
        let (output, failing) = self.take().into_output();
        *self = Self::Unloaded(Unloaded {
            position_ms,
            output,
            failing,
            mode,
        });
    }

    fn mark_output_closed(&mut self, pos: i64) {
        *self = match self.take() {
            Self::Playing(a) | Self::PausedLoaded(a, _) => {
                Self::PausedHeld(Box::new(a.loaded.copy), pos, a.next.fetching())
            }
            Self::PausedHeld(copy, pos, next) => Self::PausedHeld(copy, pos, next),
            Self::Unloaded(mut u) => {
                u.output = OutputStream::Closed;
                Self::Unloaded(u)
            }
        };
    }
}

#[derive(Debug)]
pub struct Player {
    setup: PlayerSetup,
    renderer: Box<dyn Renderer>,
    phase: Phase,
    queue: Queue,
    repeat: Repeat,
    current: Option<usize>,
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
    /// The last span handed down, by its number.
    span: u64,
    /// Why saving fails, from the first save that failed until one works:
    /// what the record's sign says. The next save tries again.
    save_failing: Option<String>,
    #[cfg(any(test, feature = "test-support"))]
    fail_at_position_ms: Option<i64>,
    #[cfg(any(test, feature = "test-support"))]
    fail_saves_after_ms: Option<i64>,
    /// The listen a resume of the current entry continues.
    resume_listen: Option<Id>,
    taken_at: Option<(Id, (i64, i64))>,
    /// Whether the device was played on at the device, and what was taken
    /// from the player for a move has not been forgotten since.
    went_on: bool,
    /// Whether a host-side audio hold paused playback and may resume it when
    /// released, unless a controller command or non-resumable hold cleared it.
    host_resume: bool,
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
    /// What the call under way has said so far. A call that works takes
    /// it as it returns; one that fails leaves it for
    /// [`settle`](Player::settle).
    events: Vec<PlayerEvent>,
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
            phase: Phase::closed(
                session.position_ms,
                if current.is_some() {
                    IdleMode::Paused(None)
                } else {
                    IdleMode::Stopped
                },
            ),
            queue,
            repeat: session.repeat,
            current,
            fetched: Vec::new(),
            attempts: 0,
            display: None,
            recorder: Recorder::default(),
            progress: Progress::default(),
            span: 0,
            save_failing: None,
            #[cfg(any(test, feature = "test-support"))]
            fail_at_position_ms: None,
            #[cfg(any(test, feature = "test-support"))]
            fail_saves_after_ms: None,
            resume_listen: session.resume_listen,
            taken_at: None,
            went_on: false,
            host_resume: false,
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
            events: Vec::new(),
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
        let active = match &self.phase {
            Phase::Playing(_) | Phase::PausedLoaded(..) => true,
            Phase::PausedHeld(..) => false,
            Phase::Unloaded(u) => {
                matches!(u.output, OutputStream::Open(_))
                    || matches!(
                        u.mode,
                        IdleMode::Buffering(..) | IdleMode::Paused(Some((_, Wait::Handoff)))
                    )
            }
        };
        active || self.recorder.has_pending_save() || self.save_failing.is_some()
    }

    fn mono(&self) -> i64 {
        self.setup.timekeeper.mono_ms()
    }

    fn output_info(&self) -> (String, u32, u32) {
        (
            self.renderer.name(),
            self.renderer.rate(),
            self.renderer.channels(),
        )
    }

    fn unload_phase(&mut self, position_ms: i64, mode: IdleMode) {
        let mono = self.mono();
        self.phase.unload(position_ms, mode, mono);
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

    /// Where the player stands, as it is saved.
    fn place(&self) -> (Option<i64>, i64, Option<Id>) {
        (self.entry_row(), self.position(), self.resume_listen)
    }

    /// Where the current entry is, as far as the output had played when
    /// last asked, and no further than it is long.
    fn position(&self) -> i64 {
        let end = |loaded: &Loaded| loaded.copy.duration_ms.max(loaded.from_ms);
        let position = self.reached();
        self.phase
            .loaded()
            .map_or(position, |loaded| position.min(end(loaded)))
    }

    /// Where the output has come to in the current entry.
    fn reached(&self) -> i64 {
        let loaded = match &self.phase {
            Phase::Playing(a) | Phase::PausedLoaded(a, _) => &a.loaded,
            Phase::PausedHeld(_, pos, _) => return *pos,
            Phase::Unloaded(u) => return u.position_ms,
        };
        let played = match loaded.ended {
            Some(played) => played,
            None if self.progress.span == loaded.span => self.progress.played,
            None => Played::default(),
        };
        let heard = played.saturating_sub(loaded.from_count).to_ms();
        loaded.from_ms.saturating_add(heard)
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
        let prepared = self.phase.active().and_then(|a| match &a.next {
            NextTrack::Loaded(_, loaded, ..) => Some(&loaded.copy),
            _ => None,
        });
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
        [self.phase.track_copy(), prepared]
            .into_iter()
            .flatten()
            .map(|copy| copy.path.as_path())
            .chain(fetched)
            .map(Path::to_path_buf)
            .collect()
    }

    /// Applies the rating, the love and the cover of the current track as they
    /// were read again off the player lock. Returns whether the displayed state
    /// changed.
    pub fn apply_said_again(&mut self, again: &TrackDisplay) -> bool {
        let Some(display) = &mut self.display else {
            return false;
        };
        if display.appearance != again.appearance {
            return false;
        }
        let said = |of: &TrackDisplay| (of.rating, of.loved, of.art);
        let changed = said(display) != said(again);
        if changed {
            (display.rating, display.loved, display.art) = said(again);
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

    /// Forgets a staged resume pointer and any unsaved continuation naming
    /// `listen_id` after the destination rejected or superseded it.
    pub fn forget_resume(&mut self, listen_id: Id) {
        if self.resume_listen == Some(listen_id) {
            self.resume_listen = None;
        }
        self.recorder.forget_continuation(listen_id);
        match &mut self.phase {
            Phase::Playing(a) | Phase::PausedLoaded(a, _) => {
                if a.loaded.copy.listen.continues == Some(listen_id) {
                    a.loaded.copy.listen.continues = None;
                }
                if let NextTrack::Loaded(_, next, ..) = &mut a.next
                    && next.copy.listen.continues == Some(listen_id)
                {
                    next.copy.listen.continues = None;
                }
            }
            Phase::PausedHeld(copy, ..) => {
                if copy.listen.continues == Some(listen_id) {
                    copy.listen.continues = None;
                }
            }
            Phase::Unloaded(_) => {}
        }
    }

    /// The state, whole.
    pub fn state(&self) -> PlayerState {
        let copy = self.phase.track_copy();
        let current = self.current.and_then(|index| {
            let entry = self.queue.get(index)?;
            Some(NowPlaying {
                entry_id: entry.entry_id,
                index,
                track: self.display.clone(),
                format: copy.map(|copy| copy.format.clone()),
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
            duration_ms: match copy {
                Some(copy) => Some(copy.duration_ms),
                None => self.display.as_ref().and_then(|track| track.duration_ms),
            },
            queue_revision: self.queue_revision,
            queue_length: self.queue.len(),
            shuffle: self.queue.shuffled(),
            repeat: self.repeat,
            output: self.output_info(),
            output_mode: self.renderer.mode(),
            output_failing: self.phase.output_failing().cloned(),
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
            self.phase.output_failing().cloned(),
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

    fn push_progress(&mut self, entry: Id, mono: i64) {
        let position_ms = self.position();
        let playing = self.progress_playing();
        self.last_progress_mono = mono;
        self.last_progress_sent = Some((entry, position_ms, playing));
        self.events.push(PlayerEvent::Progress {
            entry,
            position_ms,
            playing,
        });
    }

    /// Says the queue changed, once for each revision it comes to.
    fn queue_changed(&mut self) {
        let queue = PlayerEvent::Queue(self.queue_revision);
        if !self.events.contains(&queue) {
            self.events.push(queue);
        }
    }

    fn changed(&mut self) {
        self.revision += 1;
        // Said last, after any track it began, for the state to be the one
        // that was come to.
        self.events.retain(|event| event != &PlayerEvent::State);
        self.events.push(PlayerEvent::State);
        self.events
            .retain(|event| !matches!(event, PlayerEvent::Progress { .. }));
        if let Some(entry) = self.entry().map(|entry| entry.entry_id) {
            let mono = self.setup.timekeeper.mono_ms();
            self.push_progress(entry, mono);
        } else {
            self.last_progress_sent = None;
        }
    }

    /// Takes in what the output did since it was last asked, then saves the
    /// listens if a save is due. Every command and tick does this first.
    pub(super) fn sync(&mut self, server: &ServerStore) {
        self.take_in();
        if self.went_on && forget_player_takes(server, self.setup.player_id).is_ok() {
            self.went_on = false;
        }
        self.save(server);
    }

    /// Folds what the output said into the listens, in order, and follows
    /// the loaded track: one that ran into the track prepared after it
    /// makes that the current entry, and one whose audio ran out is moved
    /// on from by the tick.
    fn take_in(&mut self) {
        let starved = self.starved();
        let waiting_span = self
            .phase
            .loaded()
            .filter(|loaded| self.progress.span == loaded.span && self.progress.waiting)
            .map(|loaded| loaded.span);
        let progress = self.renderer.progress();
        let said = self.renderer.drain();
        let progress = if progress.lost.is_none() && self.renderer.lost().is_some() {
            self.renderer.progress()
        } else {
            progress
        };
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
            let open = self
                .recorder
                .open()
                .map(|listen| (listen.started.listen_id, listen.started.entry));
            let held_join = match event {
                Event::Ended {
                    span,
                    end: End::Joined { next } | End::Skipped { next },
                    ..
                } if self.recorder.is_holding(*span) => Some(*next),
                _ => None,
            };
            if self.progress.lost.is_some()
                && let Event::Ended {
                    span,
                    end: End::Replaced,
                    ..
                } = event
            {
                self.recorder
                    .note_span_if_unnoted(*span, EndReason::OutputLost);
            }
            self.recorder.fold(event, &time);
            let ended = self
                .recorder
                .last_closed()
                .filter(|&end| Some(end) != closed);
            if let Some((listen, reason)) = ended {
                if reason == EndReason::Finished {
                    self.begin_run();
                } else if resumable(reason)
                    && open.is_some_and(|(id, entry)| {
                        id == listen && entry.is_some() && entry == self.entry().map(|e| e.entry_id)
                    })
                {
                    self.resume_listen = Some(listen);
                }
            }
            self.follow(event, ended.is_some());
            if let Some(next) = held_join
                && self
                    .phase
                    .loaded()
                    .is_some_and(|loaded| loaded.span == next)
            {
                self.recorder.hold(next);
            }
            self.mirror(event);
            // A new listen, not a seek within the one open, or one a resume
            // carried on through an output opened again.
            if matches!(event, Event::Began { .. })
                && (self
                    .phase
                    .active_mut()
                    .is_some_and(|a| std::mem::take(&mut a.began_unsaid))
                    | (self.recorder.open().map(|listen| listen.started.listen_id)
                        != open.map(|(id, _)| id)))
                && let Some(began) = self.began()
            {
                self.events.push(began);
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
            self.push_progress(entry, mono);
        }
        if self.starved() != starved {
            self.changed();
        }
    }

    /// What the open listen is heard as, to say it began.
    fn began(&self) -> Option<PlayerEvent> {
        self.recorder.open().map(|listen| PlayerEvent::Began {
            appearance: listen.started.appearance,
            duration_ms: listen.started.track_duration_ms,
        })
    }

    fn follow(&mut self, event: &Event, heard: bool) {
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
            // A device can advance early on its own. Only a skip command
            // is known to be deliberate.
            End::Skipped { next } | End::Joined { next } => self.joined(*next),
            End::Drained | End::Failed(_) => active.ran_out = Some((end.clone(), heard)),
            End::Replaced => {}
        }
    }

    /// Follows what was done at the device. A pause there is a pause of the
    /// listen's, and playing on there resumes it; either changes nothing
    /// where the player has no track on the device, or is as it says
    /// already. The volume is the device's, so it is shown and not saved:
    /// the device says it again after a restart.
    fn mirror(&mut self, event: &Event) {
        match *event {
            Event::RemoteSeek {
                span,
                played,
                position_ms,
            } => {
                if let Some(a) = self.phase.active_mut().filter(|a| a.loaded.span == span) {
                    a.loaded.from_ms = i64::try_from(position_ms).unwrap_or(i64::MAX);
                    a.loaded.from_count = played.count();
                    self.begin_run();
                    self.seeks += 1;
                    self.taken_at = None;
                    self.changed();
                }
            }
            Event::RemotePaused if matches!(self.phase, Phase::Playing(_)) => {
                self.recorder.paused();
                let mono = self.setup.timekeeper.mono_ms();
                self.phase.pause_playing(mono);
                if self.renderer.host_held() {
                    self.host_resume = true;
                }
                self.changed();
            }
            Event::RemoteResumed if matches!(self.phase, Phase::PausedLoaded(..)) => {
                self.host_resume = false;
                self.begin_run();
                let unsaid = self.phase.resume_loaded();
                self.taken_at = None;
                self.went_on = true;
                if !unsaid {
                    self.events.extend(self.began());
                }
                self.changed();
            }
            Event::RemoteVolume { volume, muted } if volume.is_finite() => {
                let volume = f64::from(volume.clamp(0.0, 1.0));
                if (self.volume, self.muted) != (volume, muted) {
                    (self.volume, self.muted) = (volume, muted);
                    self.changed();
                }
            }
            _ => {}
        }
    }

    /// The track in hand ran into the one prepared after it, which plays
    /// now. The entry is found by its ID wherever an edit has put it since;
    /// one taken out of the queue meanwhile is let go by the next tick.
    fn joined(&mut self, next: u64) {
        let prepared = self
            .phase
            .active_mut()
            .map(|a| std::mem::replace(&mut a.next, NextTrack::None));
        match prepared {
            Some(NextTrack::Loaded(entry_id, loaded, display, _))
                if loaded.span == next
                    && let Some(index) = self.queue.index_of(entry_id) =>
            {
                if let Some(a) = self.phase.active_mut() {
                    a.loaded = *loaded;
                    a.reopened_stale = false;
                }
                self.display = display;
                self.current = Some(index);
                self.resume_listen = None;
                self.changed();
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
    fn save(&mut self, server: &ServerStore) {
        let live = self.recorder.live(self.progress);
        if !self.recorder.due(live, self.setup.checkpoint_every_ms) {
            return;
        }
        match self.save_checkpoint(server, live) {
            Ok(()) => {
                self.save_failing = None;
                if self.recorder.saved(live) {
                    self.events.push(PlayerEvent::ListenClosed);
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
            self.place(),
            self.mono(),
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
            source_revision: copy.revision_number,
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
    fn leave(&mut self, server: &ServerStore, reason: EndReason) {
        self.leave_with(server, None, reason);
    }

    /// Like [`Self::leave`], but when `only_span` is `Some`, stamps `reason`
    /// only onto that span so a healthy track joined while unloading keeps its
    /// own noted end reason rather than inheriting an error. Returns how the
    /// track active after unloading had already run out.
    fn leave_with(
        &mut self,
        server: &ServerStore,
        only_span: Option<u64>,
        reason: EndReason,
    ) -> LeftRunOut {
        self.host_resume = false;
        let before = self.recorder.last_closed();
        match only_span {
            Some(span) => self.recorder.note_span(span, reason),
            None => self.recorder.note(reason),
        }
        if self.phase.loaded().is_some() {
            self.renderer.unload();
            self.take_in();
        }
        let ran_out = match self.phase.active_mut().and_then(|a| a.ran_out.take()) {
            Some((End::Drained, heard)) => LeftRunOut::Drained { heard },
            Some((End::Failed(message), heard)) => LeftRunOut::Failed {
                message,
                heard,
                copy: self
                    .phase
                    .track_copy()
                    .map(|copy| (copy.listen.source_item, copy.listen.source_revision)),
            },
            _ => LeftRunOut::None,
        };
        let pos = self.position();
        // A listen held open across a closed output ends now.
        let now = (self.setup.clock.now_ms(), self.setup.timekeeper.mono_ms());
        self.recorder.close_held(reason, now);
        self.phase.leave_track(pos);
        let closed = self
            .recorder
            .last_closed()
            .filter(|&end| Some(end) != before);
        match closed {
            Some((listen, ended)) => self.resume_listen = resumable(ended).then_some(listen),
            None if !resumable(reason) => self.resume_listen = None,
            None => {}
        }
        self.save(server);
        ran_out
    }

    /// Opens the current entry at the current position and plays it. An
    /// entry none of whose copies opens is marked failed and the next is
    /// tried. An output that cannot be opened leaves the entry as it is,
    /// and the player paused on it where it was.
    fn start(
        &mut self,
        reason: StartReason,
        server: &ServerStore,
        library: &dyn Catalog,
    ) -> Result<(), Error> {
        self.start_entry(reason, None, server, library, true)
    }

    /// After a call that failed: says what it had said before it failed,
    /// pauses a player it left buffering on nothing it awaits, and says the
    /// state changed if that did, or if the call `changed` it, as a new
    /// revision. The server does this as every command or tick that fails
    /// returns, so that no call leaves the player stranded and what it did
    /// is said at once, whatever comes after.
    pub fn settle(&mut self, changed: bool) -> Vec<PlayerEvent> {
        // Said again even when the call said it, for the state to come after
        // any track it began and the progress to be where it stopped.
        if self.pause_if_stranded() || changed {
            self.changed();
        }
        self.take_events()
    }

    /// What the call has said, which it returns as it works. A state or
    /// progress said before a track began, as a call's sync may, is said
    /// again after it, as it now stands.
    fn take_events(&mut self) -> Vec<PlayerEvent> {
        let began = self
            .events
            .iter()
            .rposition(|event| matches!(event, PlayerEvent::Began { .. }));
        let early = |event: &PlayerEvent| {
            matches!(event, PlayerEvent::State | PlayerEvent::Progress { .. })
        };
        if let Some(began) = began
            && self.events.iter().take(began).any(early)
        {
            let state = self.events.contains(&PlayerEvent::State);
            self.events.retain(|event| !early(event));
            if state {
                self.events.push(PlayerEvent::State);
            }
            if let Some(entry) = self.entry().map(|entry| entry.entry_id) {
                let mono = self.setup.timekeeper.mono_ms();
                self.push_progress(entry, mono);
            } else {
                self.last_progress_sent = None;
            }
        }
        std::mem::take(&mut self.events)
    }

    /// Pauses a player left buffering on nothing it awaits, such as a fetch
    /// for the entry it left, so that play opens its entry again. Only a
    /// call that failed between leaving a track and starting another leaves
    /// it so, and no tick would move it on. A handoff still to start is left
    /// to the next tick. Whether it paused.
    fn pause_if_stranded(&mut self) -> bool {
        let Phase::Unloaded(u) = &self.phase else {
            return false;
        };
        let IdleMode::Buffering(reason, wait) = u.mode else {
            return false;
        };
        if matches!(wait, Wait::Handoff) || matches!(wait, Wait::Fetching(f) if self.awaits(f)) {
            return false;
        }
        self.unload_phase(
            u.position_ms,
            IdleMode::Paused(Some((reason, Wait::Starting))),
        );
        true
    }

    /// Transitions to `Stopped` at `position_ms`, preserving output state.
    pub(super) fn stop_phase(&mut self, position_ms: i64) {
        self.unload_phase(position_ms, IdleMode::Stopped);
    }

    /// As [`start`](Self::start), preparing what follows before the track
    /// plays only if `prepare_first`: otherwise the next tick does.
    fn start_entry(
        &mut self,
        mut reason: StartReason,
        mut failed_fetch: Option<(Id, String)>,
        server: &ServerStore,
        library: &dyn Catalog,
        prepare_first: bool,
    ) -> Result<(), Error> {
        loop {
            let Some(entry) = self.entry().cloned() else {
                self.stop_phase(0);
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
            let opened = self.open(&entry, reason, &mut failed_fetch, library, &roots(server)?)?;
            // A held listen that another copy ended is saved at once.
            if held && self.recorder.held().is_none() {
                self.save(server);
            }
            let pos = self.position();
            match opened {
                Opened::Elsewhere { retry } => {
                    // It plays once its master is here: the fetch is done
                    // off the player, which answers meanwhile.
                    let fetch = self.ask(&entry, retry, Some(pos));
                    self.unload_phase(pos, IdleMode::Buffering(reason, Wait::Fetching(fetch)));
                    return save_player_place(server, self.setup.player_id, self.place());
                }
                Opened::Unavailable(why) => {
                    // The hub did not answer and no cached copy is here: do
                    // not blame the track or advance through the queue.
                    self.events.push(PlayerEvent::Failed {
                        entry: entry.entry_id,
                        reason: why,
                    });
                    self.unload_phase(pos, IdleMode::Paused(Some((reason, Wait::Starting))));
                    return save_player_place(server, self.setup.player_id, self.place());
                }
                Opened::Loaded {
                    loaded,
                    began_unsaid,
                } => {
                    let mono = self.mono();
                    self.phase = Phase::PausedLoaded(
                        ActiveTrack::new(*loaded, NextTrack::None, false, began_unsaid),
                        mono,
                    );
                    self.clear_failed(server)?;
                    // Consume the one-shot fetched copy so subsequent opens
                    // (jumps, skips, repeats, resumes after output close)
                    // always revalidate against the hub while online, but for one
                    // to the entry prepared from it (`keep_prepared`). When an
                    // immediately following distinct entry shares this exact
                    // appearance (e.g. the same track queued twice in a row),
                    // let the immediate `prepare_next` reuse the copy just
                    // validated and then forget it: one that was fetched for this
                    // entry to play now. One fetched ahead, or for another entry, is
                    // not handed on, or two entries of one track could go on with it
                    // for ever.
                    let repeating_same = self
                        .following()
                        .and_then(|index| self.queue.get(index))
                        .is_some_and(|next| next.entry_id == entry.entry_id);
                    let is_validated = self
                        .fetched
                        .iter()
                        .any(|(fetch, _)| (fetch.entry, fetch.next) == (entry.entry_id, false));
                    if repeating_same || !is_validated {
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
                    self.phase.resume_loaded();
                    self.progress = self.renderer.progress();
                    self.last_progress_mono = self.mono();
                    return Ok(());
                }
                Opened::Failed(failure) if failure.is_cancelled() => {
                    self.unload_phase(pos, IdleMode::Paused(Some((reason, Wait::Starting))));
                    return save_player_place(server, self.setup.player_id, self.place());
                }
                // A listen held across a closed output ends as one the
                // output lost, and play continues it.
                Opened::Failed(failure)
                    if failure.is_output() && self.recorder.held().is_some() =>
                {
                    return self.lose_output(server, &failure);
                }
                Opened::Failed(failure) if failure.is_output() => {
                    let _ = self.renderer.close();
                    self.output_failed(&failure);
                    // Where it waits, should it go down before it plays.
                    return save_player_place(server, self.setup.player_id, self.place());
                }
                Opened::Failed(failure) => {
                    if held {
                        let now = (self.setup.clock.now_ms(), self.mono());
                        self.recorder.close_held(EndReason::Error, now);
                        self.save(server);
                    }
                    self.report_failure(server, failure.to_string(), Some(failure.reason))?;
                    self.resume_listen = None;
                    let next_mode = IdleMode::Buffering(StartReason::AutoAdvance, Wait::Starting);
                    match self.automatic_step(false) {
                        Advance::Stop => return self.stop_here(server),
                        Advance::Wrap => {
                            self.unload_phase(0, next_mode);
                            return self.wrap(StartReason::AutoAdvance, server, library);
                        }
                        Advance::Play(next) => {
                            self.current = Some(next);
                            self.unload_phase(0, next_mode);
                        }
                    }
                    reason = StartReason::AutoAdvance;
                }
            }
        }
    }

    /// Opens the first copy of an entry that works, as a span of its own,
    /// or says that one must be fetched first.
    fn open(
        &mut self,
        entry: &Entry,
        reason: StartReason,
        failed_fetch: &mut Option<(Id, String)>,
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
            let failed = failed_fetch.take_if(|(id, _)| *id == entry.entry_id);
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
        let from_ms = self.position().max(0);
        let mut elsewhere = false;
        let mut retry = false;
        for copy in copies {
            let Some(path) = copy.path(roots) else {
                elsewhere |= copy.is_elsewhere();
                continue;
            };
            let listen = self.facts(entry, &copy, reason)?;
            let span = self.next_span();
            let start = u64::try_from(from_ms).unwrap_or(0);
            let meta = meta(self.display.as_ref(), &copy, &path);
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
                            span,
                            from_ms,
                            from_count: 0,
                            ended: None,
                            copy: TrackCopy {
                                path,
                                facts: copy.facts,
                                arriving,
                                meta,
                                format,
                                duration_ms,
                                listen,
                            },
                        }),
                        began_unsaid: continues.is_some(),
                    });
                }
                // No other copy opens on an output that does not (or was cancelled).
                Err(error) if error.is_output() || error.is_cancelled() => {
                    return Ok(Opened::Failed(error));
                }
                Err(error) => {
                    self.phase.mark_output_opened(self.mono());
                    if error.is_not_arrived() {
                        // Fetched for another place in it: what this takes is not here
                        // yet, and is fetched first.
                        elsewhere = true;
                        retry |= self.take_fetched(&copy).is_some_and(|fetch| fetch.retry);
                    } else {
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
        }
        Ok(if elsewhere {
            Opened::Elsewhere { retry }
        } else if let Some(why) = hub_unreachable {
            Opened::Unavailable(why)
        } else {
            Opened::Failed(failure)
        })
    }

    /// A deliberate transport action or a normal finish starts a fresh run.
    /// This is independent of the start reason saved in history: an automatic
    /// refetch can reuse a user pick without breaking a run of errors.
    fn begin_run(&mut self) {
        self.failures_in_a_row = 0;
    }

    fn user_pick(&mut self) {
        self.begin_run();
        self.phase.set_unloaded_position(0);
        if let Phase::Unloaded(u) = &mut self.phase
            && let IdleMode::Buffering(reason, _) = &mut u.mode
        {
            *reason = StartReason::UserPick;
        }
        self.resume_listen = None;
    }

    /// Moves to the entry at `index` from its beginning, playing it if the
    /// player was playing.
    fn go_to(
        &mut self,
        index: usize,
        reason: StartReason,
        server: &ServerStore,
        library: &dyn Catalog,
    ) -> Result<(), Error> {
        let playing = self.status().wants_sound();
        self.current = Some(index);
        self.phase.set_unloaded_position(0);
        self.resume_listen = None;
        if playing {
            if let Phase::Unloaded(u) = &mut self.phase
                && let IdleMode::Buffering(r, _) = &mut u.mode
            {
                *r = reason;
            }
            self.start(reason, server, library)?;
        } else {
            self.display = self.read_display(Some(library));
        }
        save_player_place(server, self.setup.player_id, (self.entry_row(), 0, None))?;
        Ok(())
    }

    /// The command's stored answer, if it was carried out before.
    fn replayed(&mut self, server: &ServerStore, request: &Request) -> Result<Option<Done>, Error> {
        Ok(server.stored_result(request.command)?.map(|answer| Done {
            answer,
            replayed: true,
            events: self.take_events(),
        }))
    }

    /// Records a transport command's receipt with the player's place, and
    /// says what the command did.
    fn receipt(&mut self, server: &ServerStore, request: Request) -> Result<Done, Error> {
        let answer = self.record_receipt(server, request)?;
        Ok(Done {
            answer,
            replayed: false,
            events: self.take_events(),
        })
    }

    /// Records a transport command's receipt with the player's place, and
    /// gives its answer.
    fn record_receipt(&self, server: &ServerStore, request: Request) -> Result<String, Error> {
        let answer = (request.answer)(self.summary());
        record_command(
            server,
            self.setup.player_id,
            request.command,
            request.method,
            answer.clone(),
            Some(self.place()),
        )?;
        Ok(answer)
    }

    /// Takes the library's first listener as the one listening, if there
    /// is none yet: whoever plays is heard as someone.
    pub(super) fn find_listener(
        &mut self,
        server: &ServerStore,
        library: &dyn Catalog,
    ) -> Result<(), Error> {
        if self.listener.is_none() {
            let listener = library.first_listener()?.ok_or_else(no_library)?;
            set_listener(server, self.setup.player_id, listener)?;
            self.listener = Some(listener);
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
        let PlayTracks {
            tracks,
            start,
            context,
            actor,
            shuffle,
            known,
        } = what;
        if let Some(done) = self.replayed(server, &request)? {
            return Ok(done);
        }
        let library = library.ok_or(no_library())?;
        if tracks.is_empty() {
            return Err(Error::Invalid("there is nothing to play"));
        }
        self.sync(server);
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
        self.leave(server, EndReason::Replaced);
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
                    events: self.take_events(),
                });
            }
        };
        self.user_pick();
        self.fetched.clear();
        self.queue_changed();
        self.start(StartReason::UserPick, server, library)?;
        self.changed();
        Ok(Done {
            answer,
            replayed: false,
            events: self.take_events(),
        })
    }

    /// Pauses. The listen stays open across a pause of any length.
    pub fn pause(&mut self, request: Request, server: &ServerStore) -> Result<Done, Error> {
        if let Some(done) = self.replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server);
        self.host_resume = false;
        self.pause_output(server, None)?;
        self.receipt(server, request)
    }

    /// Applies a host-side audio hold (interruption or route loss): pauses any
    /// active or buffering playback, recording resume intent only when
    /// `resumable` is true and clearing any earlier resume intent otherwise.
    pub fn host_hold(
        &mut self,
        resumable: bool,
        server: &ServerStore,
    ) -> Result<Vec<PlayerEvent>, Error> {
        self.sync(server);
        let wanted_sound = self.status().wants_sound();
        if wanted_sound {
            self.pause_output(server, None)?;
        }
        if resumable {
            if wanted_sound {
                self.host_resume = true;
            }
        } else {
            self.host_resume = false;
        }
        Ok(self.take_events())
    }

    /// Releases a host-side audio hold, resuming playback if `may_resume` is
    /// true and the hold paused playback with no intervening controller command.
    pub fn host_release(
        &mut self,
        may_resume: bool,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<Vec<PlayerEvent>, Error> {
        self.sync(server);
        let resume = std::mem::take(&mut self.host_resume) && may_resume;
        let result = if resume {
            self.resume_playback(server, library)
        } else {
            Ok(())
        };
        self.renderer.host_released();
        result?;
        Ok(self.take_events())
    }

    /// Handles a host audio-services reset: clears resume intent, closes any
    /// open or held listen as `OutputLost`, tears down the dead audio output,
    /// and leaves the player paused for the next explicit Play.
    pub fn host_reset(&mut self, server: &ServerStore) -> Result<Vec<PlayerEvent>, Error> {
        self.sync(server);
        self.host_resume = false;
        let had_audio = self.phase.loaded().is_some()
            || self.recorder.held().is_some()
            || self.status().wants_sound();
        if had_audio {
            let failure =
                RenderError::output(OutputProblemReason::Lost, None, "audio services were reset");
            self.lose_output(server, &failure)?;
            self.changed();
        } else {
            let _ = self.close_output();
        }
        Ok(self.take_events())
    }

    fn pause_output(&mut self, server: &ServerStore, expected: Option<Id>) -> Result<(), Error> {
        match &self.phase {
            Phase::Playing(_) => {
                self.renderer.pause();
                self.take_in();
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
                    self.phase.pause_playing(self.mono());
                }
                self.sync(server);
                self.changed();
            }
            // Nothing plays yet. A fetch under way goes on, and play opens
            // the entry from where it waits.
            Phase::Unloaded(u) if matches!(u.mode, IdleMode::Buffering(..)) => {
                self.phase.pause_playing(self.mono());
                self.changed();
            }
            _ => {}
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
        if let Some(done) = self.replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server);
        self.host_resume = false;
        self.resume_playback(server, library)?;
        self.receipt(server, request)
    }

    fn resume_playback(
        &mut self,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<(), Error> {
        self.taken_at = None;
        if self.status().wants_sound() || self.current.is_none() {
            return Ok(());
        }
        self.begin_run();
        // A stale paused output would stall: close it so it reopens below.
        if matches!(self.phase, Phase::PausedLoaded(..)) && self.renderer.stale() {
            self.close_output();
        }
        match &self.phase {
            Phase::PausedLoaded(track, _) => {
                let span = track.loaded.span;
                if let Err(failure) = self.renderer.check_unchanged(span) {
                    if !failure.is_cancelled() {
                        self.fail_track(server, library, &failure, true)?;
                    }
                    self.changed();
                    return Ok(());
                }
                self.renderer.play();
                let began_unsaid = self.phase.resume_loaded();
                self.progress = self.renderer.progress();
                // Through an output opened again, it is said to begin once
                // it is heard, should that output never play: so too where
                // a pause came before it was.
                if !began_unsaid {
                    self.events.extend(self.began());
                }
                self.changed();
            }
            Phase::PausedHeld(..) => {
                self.reopen_held(Reopen::Resume, server, library)?;
                self.changed();
            }
            Phase::Unloaded(u) => {
                let reason = match u.mode {
                    IdleMode::Paused(Some((reason, _))) => reason,
                    _ if self.resume_listen.is_some() => StartReason::Resume,
                    _ => StartReason::UserPick,
                };
                let library = library.ok_or(no_library())?;
                self.find_listener(server, library)?;
                self.start(reason, server, library)?;
                self.changed();
            }
            Phase::Playing(_) => {}
        }
        Ok(())
    }

    /// Stops: the listen ends as `stopped`, and play starts the entry again
    /// from its beginning.
    pub fn stop(&mut self, request: Request, server: &ServerStore) -> Result<Done, Error> {
        if let Some(done) = self.replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server);
        self.host_resume = false;
        if self.status() != Status::Stopped {
            self.leave(server, EndReason::Stopped);
            self.stop_phase(0);
            self.resume_listen = None;
            self.fetched.clear();
            self.changed();
        }
        self.receipt(server, request)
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
        self.sync(server);
        if let Some(library) = library {
            self.recorder.leaves(library);
        }
        self.leave(server, EndReason::Stopped);
        self.stop_phase(0);
        self.resume_listen = None;
        self.fetched.clear();
        self.display = None;
        self.listener = None;
        leave_listener(server, self.setup.player_id, self.entry_row())?;
        self.changed();
        Ok(self.take_events())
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
        if let Some(done) = self.replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server);
        if self
            .entry()
            .is_some_and(|current| current.entry_id == entry)
        {
            self.host_resume = false;
            self.begin_run();
            self.seek_to(position_ms, EndReason::Jump, server, library)?;
            self.changed();
        }
        self.receipt(server, request)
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
    ) -> Result<(), Error> {
        self.taken_at = None;
        self.seeks += 1;
        // A stale or host-suspended output, paused, would never take the seek:
        // close it so the held arm below moves its place.
        if matches!(self.phase, Phase::PausedLoaded(..))
            && (self.renderer.stale() || self.renderer.host_suspended())
        {
            self.close_output();
        }
        let Some(loaded) = self.phase.loaded().cloned() else {
            // Nothing is open to say how long it is, but the held copy or library may know.
            let end = self
                .phase
                .track_copy()
                .map(|copy| copy.duration_ms)
                .or_else(|| self.display.as_ref().and_then(|track| track.duration_ms))
                .unwrap_or(i64::MAX);
            let target = position_ms.clamp(0, end.max(0));
            self.phase.set_unloaded_position(target);
            self.fetch_from_here(target);
            // A listen held while its track is opened afresh moves too.
            self.recorder.seek_held(target);
            self.sync(server);
            return Ok(());
        };
        let target = position_ms.clamp(0, loaded.copy.duration_ms);
        // Should the listen have ended by the time it begins, it opens
        // one of its own.
        let mut listen = Started {
            listen_id: new_id(self.setup.clock.now_ms(), &*self.setup.entropy)?,
            ..loaded.copy.listen.clone()
        };
        let span = self.next_span();
        self.recorder.note(cut);
        let to = u64::try_from(target).unwrap_or(0);
        if let Err(failure) = self.renderer.seek(loaded.span, to, span) {
            if failure.is_not_arrived() {
                return self.wait_for_more(&loaded, Some(target), server, library);
            }
            let wants = self.status().wants_sound();
            return self.fail_track(server, library, &failure, wants);
        }
        // The output may have begun the span replaced since the player last
        // took in what it said: this carries on whichever listen that is.
        let continues = self.recorder.listen_of(loaded.span);
        self.register(span, &mut listen, target, continues);
        if let Some(a) = self.phase.active_mut() {
            a.loaded.from_count = 0;
            a.loaded.span = span;
            a.loaded.from_ms = target;
            a.loaded.copy.listen = listen;
            a.loaded.ended = None;
            // The renderer let a track queued after this one go: it is
            // prepared again at once.
            if a.next.is_prepared() {
                a.next = NextTrack::None;
            }
            a.ran_out = None;
        }
        self.sync(server);
        self.try_prepare_next(server, library);
        Ok(())
    }

    /// The current entry, waiting for its master, is to play from another place
    /// in it: that is fetched, and no longer the place it was to.
    fn fetch_from_here(&mut self, position_ms: i64) {
        let Some(fetch) = self
            .phase
            .fetching()
            .filter(|fetch| self.awaits(*fetch) && fetch.position_ms != position_ms)
        else {
            return;
        };
        if let Some(entry) = self.entry().cloned() {
            let next = self.ask(&entry, fetch.retry, Some(position_ms));
            if let Phase::Unloaded(u) = &mut self.phase
                && let IdleMode::Buffering(_, Wait::Fetching(current))
                | IdleMode::Paused(Some((_, Wait::Fetching(current)))) = &mut u.mode
            {
                *current = next;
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
    ) -> Result<(), Error> {
        let library = library.ok_or(no_library())?;
        let wants = self.status().wants_sound();
        self.recorder.hold(loaded.span);
        self.renderer.unload();
        self.take_in();
        let position_ms = sought.unwrap_or_else(|| self.position());
        if let Some(sought) = sought {
            self.recorder.seek_held(sought);
        }
        let reason = loaded.copy.listen.start_reason;
        self.unload_phase(
            position_ms,
            IdleMode::Paused(Some((reason, Wait::Starting))),
        );
        self.save(server);
        // What it continues is the listen held, if any.
        if self.open_listen().is_some() {
            self.resume_listen = None;
        }
        if wants {
            self.start_entry(reason, None, server, library, false)
        } else {
            save_player_place(server, self.setup.player_id, self.place())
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
        if let Some(done) = self.replayed(server, &request)? {
            return Ok(done);
        }
        self.sync(server);
        let on_it = self.entry().is_some_and(|current| current.entry_id == from);
        let command = request.command;
        let mut restarting = false;
        if let (true, Some(index)) = (on_it, self.current) {
            self.host_resume = false;
            let library = library.ok_or(no_library())?;
            let before = match self.repeat {
                Repeat::All => self.queue.before(index).or_else(|| self.queue.last()),
                Repeat::Off | Repeat::One => self.queue.before(index),
            };
            match (direction, before) {
                (Direction::Next, _) => {
                    let target = self.queue.after(index);
                    let wraps = target.is_none() && self.repeat == Repeat::All;
                    if (target.is_some() || wraps) && self.status().wants_sound() {
                        self.find_listener(server, library)?;
                    }
                    self.begin_run();
                    let lands_on = target.or_else(|| self.queue.first().filter(|_| wraps));
                    match lands_on {
                        Some(next) if self.status().wants_sound() => self.keep_prepared(next),
                        _ => self.fetched.clear(),
                    }
                    self.leave(server, EndReason::Next);
                    match target {
                        Some(next) => {
                            self.go_to(next, StartReason::UserPick, server, library)?;
                        }
                        None if wraps => {
                            self.wrap(StartReason::UserPick, server, library)?;
                        }
                        None => {
                            self.stop_phase(0);
                        }
                    }
                }
                (Direction::Previous, Some(before))
                    if self.position() <= RESTART_AFTER_MS
                        && !self.restarted.contains(&command) =>
                {
                    if self.status().wants_sound() {
                        self.find_listener(server, library)?;
                    }
                    self.begin_run();
                    self.fetched.clear();
                    self.leave(server, EndReason::Previous);
                    self.go_to(before, StartReason::UserPick, server, library)?;
                }
                (Direction::Previous, _) => {
                    self.begin_run();
                    restarting = true;
                    self.fetched.clear();
                    let cut = EndReason::Previous;
                    let restarted = self.seek_to(0, cut, server, Some(library));
                    restarted.inspect_err(|_| self.remember_restart(command))?;
                }
            }
            self.changed();
        }
        let done = self.receipt(server, request);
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
        self.sync(server);
        if self.phase.loaded().is_some()
            && self
                .entry()
                .is_some_and(|entry| entry.failed_reason.is_some())
        {
            self.clear_failed(server)?;
        }
        if let Phase::Unloaded(u) = &mut self.phase {
            match &mut u.mode {
                IdleMode::Buffering(reason, w @ Wait::Handoff) => {
                    // Once: a start that fails leaves the player buffering on
                    // nothing, and settling pauses it there for play to try again.
                    let reason = *reason;
                    *w = Wait::Starting;
                    let library = library.ok_or(no_library())?;
                    self.find_listener(server, library)?;
                    self.start(reason, server, library)?;
                    self.changed();
                }
                IdleMode::Paused(Some((_, w @ Wait::Handoff))) => {
                    *w = Wait::Starting;
                    self.display = self.read_display(library);
                    self.changed();
                }
                _ => {}
            }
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
            self.lose_output(server, &lost)?;
            self.changed();
            return Ok(self.take_events());
        }
        // Nothing more of its master is coming: whether the hub has it still is
        // asked again, and the player pauses where it is if it does not answer.
        if self.starved()
            && let Some(loaded) = self.phase.loaded().cloned()
            && self.renderer.cut_off().is_some()
        {
            self.wait_for_more(&loaded, None, server, library)?;
            self.changed();
            return Ok(self.take_events());
        }
        let moved_on = match self.phase.active_mut().and_then(|a| a.ran_out.take()) {
            Some((End::Failed(failed), heard)) => {
                self.blame_copy(library);
                self.leave(server, EndReason::Error);
                self.report_failure(server, failed, (!heard).then_some("unreadable"))
                    .and_then(|()| self.advance(false, server, library))
            }
            Some((End::Joined { .. }, _)) => {
                // It ran into a track taken out of the queue, which stops.
                self.leave(server, EndReason::Removed);
                self.advance(true, server, library)
            }
            Some(_) => {
                self.leave(server, EndReason::Finished);
                self.advance(true, server, library)
            }
            None => Ok(()),
        };
        // A track left with nothing fetched in its place would wait for
        // ever: it pauses there for play to try again, and what the tick
        // did, the listen it closed and the failure, is still said.
        if let Err(error) = moved_on {
            tracing::error!(%error, "could not move on from the track that ended");
            self.pause_if_stranded();
            self.changed();
            return Ok(self.take_events());
        }
        self.reopen_if_stale(server, library)?;
        self.close_if_idle();
        self.try_prepare_next(server, library);
        let mono = self.setup.timekeeper.mono_ms();
        if matches!(self.phase, Phase::Playing(_))
            && mono - self.last_progress_mono >= PROGRESS_EVERY_MS
            && let Some(entry) = self.entry().map(|entry| entry.entry_id)
        {
            // An MP3 that does not say how long it is can be longer than the library
            // has it. A client shows no position past the length it was told, so it
            // is told the length so far. A listen keeps the one it began with.
            let reached = self.reached();
            if let Some(active) = self.phase.active_mut()
                && reached > active.loaded.copy.duration_ms + OUTLASTS_MS
            {
                active.loaded.copy.duration_ms = reached;
                self.changed();
                return Ok(self.take_events());
            }
            let position_ms = self.position();
            let playing = self.progress_playing();
            // Do not snap a client's carried playhead backward when a
            // coarse-clocked renderer simply has not polled its next step yet.
            let stale = playing
                && self.last_progress_sent == Some((entry, position_ms, true))
                && mono - self.last_progress_mono < 2 * PROGRESS_EVERY_MS;
            if !stale {
                self.push_progress(entry, mono);
            }
        }
        Ok(self.take_events())
    }

    /// Closes the output once the player has wanted no sound for
    /// `close_output_after_ms`, or at once if the output has gone stale.
    /// See "Audio pipeline" in docs/internals/playback.md.
    fn close_if_idle(&mut self) {
        if self.renderer.host_held() {
            return;
        }
        let since = match &self.phase {
            Phase::PausedLoaded(_, since) => *since,
            Phase::Unloaded(u) => match u.output {
                OutputStream::Open(Some(since)) => since,
                _ => return,
            },
            _ => return,
        };
        if self.mono() - since >= self.setup.close_output_after_ms || self.renderer.stale() {
            self.close_output();
        }
    }

    /// Lets the output go while nothing plays. A track loaded, paused, is
    /// let go with it, but its listen stays open, and play loads it again
    /// where it was: nothing the state says changes.
    fn close_output(&mut self) -> bool {
        self.close_output_with(false)
    }

    fn close_output_with(&mut self, keep_session: bool) -> bool {
        let closed = if keep_session {
            self.renderer.close_for_reopen()
        } else {
            self.renderer.close()
        };
        if !closed {
            self.take_in();
            return false;
        }
        if let Some(loaded) = self.phase.loaded() {
            // Before its span's end is taken in.
            self.recorder.hold(loaded.span);
        }
        self.take_in();
        let pos = self.position();
        self.phase.mark_output_closed(pos);
        true
    }

    /// A playing output whose stream has gone stale (stopped asking for frames
    /// or, on a host-managed output, reported `StreamInvalidated`) is closed
    /// and opened afresh under the track while keeping an active host session
    /// intact, once per track (reset on a gapless join or a new play). While
    /// the host gate is held, reopening waits until release. A second stale
    /// stream in the same track is not replaced again: if its callbacks stop,
    /// it falls to the stall rule and the player waits on it as output lost.
    /// See "Audio pipeline" in docs/internals/playback.md.
    fn reopen_if_stale(
        &mut self,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<(), Error> {
        let Phase::Playing(a) = &mut self.phase else {
            return Ok(());
        };
        // `sync()` above already pauses a hold observed during `drain()`;
        // checking `host_held()` here guards a concurrent `host.hold()`
        // landing between `sync()` and this reopen.
        if a.reopened_stale || self.renderer.host_held() || !self.renderer.stale() {
            return Ok(());
        }
        // Before it opens again: a gapless join or a new play resets it.
        let began_unsaid = a.began_unsaid;
        a.reopened_stale = true;
        let output = self.output_info();
        if !self.close_output_with(true) {
            return Ok(());
        }
        let result = self.reopen_held(Reopen::Stale { began_unsaid }, server, library);
        // If reopening leaves no output open (for example when cancelled before
        // activation), pay the deactivation we deferred above when unheld.
        self.renderer.host_released();
        let reopened = result?;
        if !reopened || self.output_info() != output {
            self.changed();
        }
        Ok(())
    }

    /// Opens the output again under a paused track whose output was closed,
    /// loading it where it was as a span that carries its listen on, and plays
    /// it. Returns whether it reopened and began playing. An output that cannot
    /// be opened leaves the player waiting on it. A missing or unarrived file
    /// is not blamed: the entry is opened afresh from its copies, and its
    /// listen carries on in the same audio. The next track is prepared at the
    /// next tick, so nothing but the output is opened before it plays.
    fn reopen_held(
        &mut self,
        how: Reopen,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<bool, Error> {
        let (reopened_stale, began_unsaid) = match how {
            Reopen::Resume => (false, true),
            Reopen::Stale { began_unsaid } => (true, began_unsaid),
        };
        let listen_id = new_id(self.setup.clock.now_ms(), &*self.setup.entropy)?;
        let Phase::PausedHeld(mut copy, from_ms, next_fetch) = self.phase.take() else {
            return Ok(false);
        };
        if let Some(entry) = self.entry() {
            self.renderer.set_replay_gain(gain_for(entry));
        }
        // Should no listen have begun yet, it opens one of its own.
        let mut listen = Started {
            listen_id,
            ..copy.listen.clone()
        };
        let span = self.next_span();
        let start = u64::try_from(from_ms).unwrap_or(0);
        let opened = match &copy.arriving {
            Some(arriving) => self
                .renderer
                .load_arriving(&copy.path, arriving, &copy.meta, start, span),
            None => self
                .renderer
                .load(&copy.path, copy.facts, &copy.meta, start, span),
        };
        match opened {
            Ok(_) => {}
            // Gone, as a master a satellite kept and has let go is, or still
            // arriving where it is to play from: the entry is opened afresh. A
            // file changed is never played under the listen of the one it
            // replaced.
            Err(failure) if failure.reason == "missing" || failure.is_not_arrived() => {
                let reason = copy.listen.start_reason;
                // What it continues is the listen held, if any.
                if self.open_listen().is_some() {
                    self.resume_listen = None;
                }
                self.phase.mark_output_opened(self.mono());
                self.unload_phase(from_ms, IdleMode::Buffering(reason, Wait::Starting));
                let Some(library) = library else {
                    self.phase.pause_playing(self.mono());
                    return Err(no_library());
                };
                self.start_entry(reason, None, server, library, false)
                    .inspect_err(|_| self.phase.pause_playing(self.mono()))?;
                return Ok(false);
            }
            Err(failure)
                if matches!(how, Reopen::Stale { .. })
                    && self.renderer.host_held()
                    && (failure.is_cancelled() || failure.is_output()) =>
            {
                // Held: closes any installed replacement while deferring deactivation to release.
                let _ = self.renderer.close();
                self.phase = Phase::PausedHeld(copy, from_ms, next_fetch);
                self.recorder.paused();
                self.host_resume = true;
                self.save(server);
                return Ok(false);
            }
            Err(failure) => {
                self.phase = Phase::PausedHeld(copy, from_ms, next_fetch);
                self.fail_track(server, library, &failure, true)
                    .inspect_err(|_| self.phase.pause_playing(self.mono()))?;
                return Ok(false);
            }
        }
        let continues = self.open_listen();
        self.register(span, &mut listen, from_ms, continues);
        copy.listen = listen;
        let loaded = Loaded {
            span,
            from_ms,
            from_count: 0,
            ended: None,
            copy: *copy,
        };
        let next = next_fetch.map_or(NextTrack::None, NextTrack::Fetching);
        let mono = self.mono();
        self.phase = Phase::PausedLoaded(
            ActiveTrack::new(loaded, next, reopened_stale, began_unsaid),
            mono,
        );
        self.clear_failed(server)?;
        self.renderer.play();
        if let Phase::PausedLoaded(track, _) = self.phase.take() {
            self.phase = Phase::Playing(track);
        }
        self.progress = self.renderer.progress();
        Ok(true)
    }

    /// Clears a prior failure on the current entry once it plays, here and
    /// in the store, and says the queue changed.
    fn clear_failed(&mut self, server: &ServerStore) -> Result<(), Error> {
        let player_id = self.setup.player_id;
        let Some(entry) = self.entry_mut() else {
            return Ok(());
        };
        if entry.failed_reason.is_none() {
            return Ok(());
        }
        clear_failed(server, player_id, entry.row)?;
        entry.failed_reason = None;
        self.queue_changed();
        Ok(())
    }

    /// Every track error is reported. A decode error after audio began
    /// ends the listen in error without marking the entry unplayable.
    fn report_failure(
        &mut self,
        server: &ServerStore,
        reason: String,
        mark: Option<&str>,
    ) -> Result<(), Error> {
        let Some(entry) = self.entry().map(|entry| entry.entry_id) else {
            return Ok(());
        };
        self.report_failure_for(server, entry, reason, mark)
    }

    /// Reports and optionally marks a failure on `entry_id` specifically,
    /// without transferring the failure if `self.current` has since moved.
    fn report_failure_for(
        &mut self,
        server: &ServerStore,
        entry_id: Id,
        reason: String,
        mark: Option<&str>,
    ) -> Result<(), Error> {
        self.events.push(PlayerEvent::Failed {
            entry: entry_id,
            reason,
        });
        let player_id = self.setup.player_id;
        if let Some(mark) = mark
            && let Some(index) = self.queue.index_of(entry_id)
            && let Some(entry) = self.queue.get_mut(index)
        {
            mark_failed(server, player_id, entry.row, mark.to_owned())?;
            entry.failed_reason = Some(mark.to_owned());
            self.queue_changed();
        }
        Ok(())
    }

    /// The output went away or could not be opened: no track is to blame,
    /// so none is marked and the player does not move on. It waits, paused where it
    /// is, and says why until a track opens on the output again.
    fn output_failed(&mut self, failure: &RenderError) {
        self.host_resume = false;
        let pos = self.position();
        let since_ms = self
            .phase
            .output_failing()
            .map_or_else(|| self.setup.clock.now_ms(), |failing| failing.since_ms);
        let failing = OutputFailing {
            since_ms,
            detail: failure.message.clone(),
            reason: failure.fault.as_ref().map(|fault| fault.reason),
            source: failure
                .fault
                .as_ref()
                .and_then(|fault| fault.source.clone()),
        };
        self.phase = Phase::Unloaded(Unloaded {
            position_ms: pos,
            output: OutputStream::Closed,
            failing: Some(failing),
            mode: IdleMode::Paused(None),
        });
        if let Some(entry) = self.entry().map(|entry| entry.entry_id) {
            self.events.push(PlayerEvent::Failed {
                entry,
                reason: failure.to_string(),
            });
        }
    }

    /// The output went away, or stopped answering, with a track in hand:
    /// the listen ends there, and the player waits, paused at that place.
    /// Play opens the output again and continues the listen, as a resume
    /// after a restart does.
    fn lose_output(&mut self, server: &ServerStore, failure: &RenderError) -> Result<(), Error> {
        self.leave(server, EndReason::OutputLost);
        let _ = self.renderer.close();
        self.output_failed(failure);
        save_player_place(server, self.setup.player_id, self.place())
    }

    /// Says which copy the track in hand was played from, as it is found that
    /// it cannot be played on.
    fn blame_copy(&self, library: Option<&dyn Catalog>) {
        if let (Some(copy), Some(library)) = (self.phase.track_copy(), library) {
            library.could_not_play(copy.listen.source_item, copy.listen.source_revision);
        }
    }

    /// The track in hand cannot be played on: what it played is counted and its
    /// listen ends as an error (or as finished if playback crossed a gapless
    /// boundary before the error took effect), the failing entry is marked with
    /// why, and the player moves on. When playback has already crossed into a
    /// different healthy entry, that entry stays loaded (or restarts from 0 if
    /// unloading interrupted it) without inheriting the error; a joined track
    /// that shares the failed file is revalidated before being kept, and a
    /// joined track's own drain or decoder failure is preserved. Where the
    /// output is what failed, no track is blamed and the player waits on it.
    fn fail_track(
        &mut self,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
        failure: &RenderError,
        wants_sound: bool,
    ) -> Result<(), Error> {
        if failure.is_cancelled() {
            // Cancelled before changing transport (e.g. UPnP file check on
            // seek): preserve the current Playing/Paused phase so the
            // cancelling command (`pause`, `stop`, `clear`) acts on real state.
            return Ok(());
        }
        if failure.is_output() {
            return self.lose_output(server, failure);
        }
        let failed_entry = self.entry().map(|entry| entry.entry_id);
        let failed_span = self.phase.loaded().map(|loaded| loaded.span);
        let failed_path = self.phase.track_copy().map(|copy| copy.path.clone());
        if failure.reason == "unreadable" {
            self.blame_copy(library);
        }
        let mut joined_failure = None;
        if failed_span.is_some() {
            self.take_in();
            // If playback already crossed gaplessly into a different healthy
            // entry before the failed call returned, keep that track loaded
            // and attach the error only to the entry that failed. Revalidate a
            // joined entry that shares the failed file path before keeping it.
            if self.entry().map(|entry| entry.entry_id) != failed_entry
                && let Some(active) = self.phase.active()
                && active.loaded.ended.is_none()
                && active.ran_out.is_none()
            {
                let same_file = failed_path
                    .as_deref()
                    .is_some_and(|path| path == active.loaded.copy.path.as_path());
                let check = if same_file {
                    self.renderer.check_unchanged(active.loaded.span)
                } else {
                    Ok(())
                };
                match check {
                    Ok(()) => {
                        self.save(server);
                        if let Some(entry_id) = failed_entry {
                            self.report_failure_for(
                                server,
                                entry_id,
                                failure.to_string(),
                                Some(failure.reason),
                            )?;
                        }
                        self.clear_failed(server)?;
                        self.failures_in_a_row += 1;
                        self.try_prepare_next(server, library);
                        return Ok(());
                    }
                    Err(error) if error.is_output() || error.is_cancelled() => {
                        self.save(server);
                        if let Some(entry_id) = failed_entry {
                            self.report_failure_for(
                                server,
                                entry_id,
                                failure.to_string(),
                                Some(failure.reason),
                            )?;
                        }
                        if error.is_output() {
                            return self.lose_output(server, &error);
                        }
                        return Ok(());
                    }
                    Err(error) => {
                        if error.reason == "unreadable" {
                            self.blame_copy(library);
                        }
                        joined_failure = Some(error);
                    }
                }
            }
        }
        let protect_next = joined_failure.is_none()
            && self.phase.active().is_some_and(|a| {
                matches!(
                    &a.next,
                    NextTrack::Loaded(entry_id, loaded, ..)
                        if Some(*entry_id) != failed_entry
                            && self.queue.index_of(*entry_id).is_some()
                            && failed_path.as_deref() != Some(loaded.copy.path.as_path())
                )
            });
        let only_span = protect_next.then_some(failed_span).flatten();
        let ran_out = self.leave_with(server, only_span, EndReason::Error);
        let joined_other = self.entry().map(|entry| entry.entry_id) != failed_entry;
        if wants_sound && !self.status().wants_sound() {
            let pos = self.position();
            self.phase.mark_output_opened(self.mono());
            self.unload_phase(
                pos,
                IdleMode::Buffering(StartReason::AutoAdvance, Wait::Starting),
            );
        }
        if let Some(entry_id) = failed_entry {
            self.report_failure_for(server, entry_id, failure.to_string(), Some(failure.reason))?;
        }
        if joined_other {
            if let Some(error) = joined_failure {
                // Count the failed entry here; `advance(false)` counts the joined one.
                self.failures_in_a_row += 1;
                self.report_failure(server, error.to_string(), Some(error.reason))?;
                return self.advance(false, server, library);
            }
            match ran_out {
                LeftRunOut::Drained { heard } => {
                    self.clear_failed(server)?;
                    // A zero-frame drain did not finish a listen, so `advance(false)` counts
                    // the original entry's failure against `FAILURES_BEFORE_STOP`.
                    return self.advance(heard, server, library);
                }
                LeftRunOut::Failed {
                    message,
                    heard,
                    copy,
                } => {
                    if heard {
                        self.clear_failed(server)?;
                    }
                    if let (Some((source_item, source_revision)), Some(library)) = (copy, library) {
                        library.could_not_play(source_item, source_revision);
                    }
                    // Count the failed entry here; `advance(false)` counts the joined one.
                    self.failures_in_a_row += 1;
                    self.report_failure(server, message, (!heard).then_some("unreadable"))?;
                    return self.advance(false, server, library);
                }
                LeftRunOut::None => {
                    self.failures_in_a_row += 1;
                    if self.failures_in_a_row < FAILURES_BEFORE_STOP
                        && let (Some(index), Some(library)) = (self.current, library)
                    {
                        self.go_to(index, StartReason::AutoAdvance, server, library)?;
                    } else {
                        self.stop_here(server)?;
                    }
                    self.changed();
                    return Ok(());
                }
            }
        }
        self.advance(false, server, library)
    }

    fn stop_here(&mut self, server: &ServerStore) -> Result<(), Error> {
        self.stop_phase(0);
        self.resume_listen = None;
        save_player_place(server, self.setup.player_id, (self.entry_row(), 0, None))
    }

    /// Both the open loop and the end of a loaded track come here once
    /// per entry. An error skips repeat-one and never wraps to itself.
    fn automatic_step(&mut self, finished: bool) -> Advance {
        let next = if finished {
            self.following()
        } else {
            self.failures_in_a_row += 1;
            if self.failures_in_a_row >= FAILURES_BEFORE_STOP {
                return Advance::Stop;
            }
            self.current.and_then(|index| self.queue.after(index))
        };
        if let Some(next) = next {
            Advance::Play(next)
        } else if self.current.is_some()
            && self.repeat == Repeat::All
            && (finished || self.queue.len() > 1)
        {
            Advance::Wrap
        } else {
            Advance::Stop
        }
    }

    fn advance(
        &mut self,
        finished: bool,
        server: &ServerStore,
        library: Option<&dyn Catalog>,
    ) -> Result<(), Error> {
        match (self.automatic_step(finished), library) {
            (Advance::Play(next), Some(library)) => {
                self.go_to(next, self.follows_by(next), server, library)?;
            }
            (Advance::Wrap, Some(library)) => {
                self.wrap(StartReason::AutoAdvance, server, library)?;
            }
            _ => self.stop_here(server)?,
        }
        self.changed();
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
        let Some((entry_id, decided)) = self.phase.active().and_then(|a| match &a.next {
            NextTrack::Loaded(entry_id, loaded, ..) => {
                Some((*entry_id, Some(loaded.copy.listen.start_reason)))
            }
            NextTrack::Declined(entry_id) => Some((*entry_id, None)),
            NextTrack::None | NextTrack::Fetching(_) => None,
        }) else {
            return;
        };
        let follows = self.following().and_then(|index| {
            let entry = self.queue.get(index)?.entry_id;
            Some((entry, self.follows_by(index)))
        });
        if follows.is_some_and(|(entry, reason)| {
            entry == entry_id && decided.is_none_or(|decided| decided == reason)
        }) {
            return;
        }
        if self.renderer.cancel_next()
            && let Some(a) = self.phase.active_mut()
        {
            a.next = NextTrack::None;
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
                a.next = NextTrack::Declined(entry_id);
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
        if !self
            .phase
            .active()
            .is_some_and(|a| !a.next.is_prepared() && a.ran_out.is_none())
        {
            return Ok(());
        }
        let Some((entry, reason)) = self.following().and_then(|index| {
            let entry = self.queue.get(index)?.clone();
            Some((entry, self.follows_by(index)))
        }) else {
            // Nothing follows: a fetch for what did is let go.
            if let Some(a) = self.phase.active_mut() {
                a.next = NextTrack::None;
            }
            return Ok(());
        };
        // Its master is being fetched: it is asked for once. One fetched
        // for an entry that no longer follows is let go.
        match self.phase.active().and_then(|a| a.next.fetching()) {
            Some(fetch) if fetch.entry == entry.entry_id => return Ok(()),
            Some(_) => {
                if let Some(a) = self.phase.active_mut() {
                    a.next = NextTrack::None;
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
                a.next = NextTrack::Fetching(fetch);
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
                    // Now that it has opened, it may be replaced again if it no
                    // longer does.
                    let fetched = self.take_fetched(copy).map(|fetch| {
                        let fetch = Fetch {
                            retry: false,
                            ..fetch
                        };
                        Box::new((fetch, copy.clone()))
                    });
                    let duration_ms = duration_of(copy, &format);
                    let mut listen = Started {
                        track_duration_ms: duration_ms,
                        ..listen
                    };
                    self.register(span, &mut listen, 0, None);
                    let loaded = Loaded {
                        span,
                        from_ms: 0,
                        from_count: 0,
                        ended: None,
                        copy: TrackCopy {
                            path,
                            facts: copy.facts,
                            arriving,
                            meta,
                            format,
                            duration_ms,
                            listen,
                        },
                    };
                    opened = Some((loaded, fetched));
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
                a.next = NextTrack::Fetching(fetch);
            }
            return Ok(());
        }
        if let Some(a) = self.phase.active_mut() {
            a.next = match opened {
                Some((loaded, fetched)) => {
                    NextTrack::Loaded(entry.entry_id, Box::new(loaded), display, fetched)
                }
                None => NextTrack::Declined(entry.entry_id),
            };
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
            Phase::Unloaded(u) => match u.mode {
                IdleMode::Buffering(_, Wait::Fetching(f)) if self.awaits(f) => Some(f),
                _ => None,
            },
            Phase::Playing(a) if self.heard() => a.next.fetching(),
            _ => None,
        }
    }

    /// Whether the current entry waits for its master, to play or paused
    /// before it could.
    fn waits_for_master(&self) -> bool {
        let Phase::Unloaded(u) = &self.phase else {
            return false;
        };
        matches!(u.mode, IdleMode::Buffering(..) | IdleMode::Paused(Some(_)))
    }

    /// Whether the player still waits for `fetch`, playing or paused.
    pub fn awaits(&self, fetch: Fetch) -> bool {
        let current = self
            .phase
            .fetching()
            .filter(|fetching| self.entry().is_some_and(|on| on.entry_id == fetching.entry));
        current == Some(fetch) || self.phase.next_fetching() == Some(fetch)
    }

    /// The tracks whose masters the player waits for, and reads nothing of yet.
    pub fn awaited(&self) -> Vec<Id> {
        let current = self
            .current_appearance()
            .filter(|_| self.waits_for_master());
        let next = self.phase.next_fetching().map(|fetch| fetch.appearance);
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
        self.sync(server);
        let current = self.entry().map(|entry| entry.appearance);
        let waiting = self.status() == Status::Buffering
            && match &outcome {
                Ok(_) => current == Some(fetch.appearance),
                Err(_) => self.phase.fetching() == Some(fetch),
            };
        let next = self.following().and_then(|index| self.queue.get(index));
        let joins = self.phase.active().is_some_and(|a| !a.next.is_prepared())
            && next.is_some_and(|next| next.appearance == fetch.appearance);
        // A failure is for the entry that asked, not another of its track.
        let next_asked = joins && next.is_some_and(|next| next.entry_id == fetch.entry);
        // A copy fetched answers whatever asked for its track; a failure only
        // the attempt that asked.
        let asked_next = self.phase.next_fetching() == Some(fetch);
        // Still arriving, for a track left since it was fetched: kept, it would
        // go on arriving for nothing.
        let left = !(waiting || joins || self.awaits(fetch));
        if outcome
            .as_ref()
            .is_ok_and(|copy| left && copy.arriving().is_some())
        {
            return Ok(self.take_events());
        }
        if self.phase.next_fetching().is_some_and(|asked| {
            asked == fetch || (outcome.is_ok() && asked.appearance == fetch.appearance)
        }) {
            self.phase.clear_next_fetching();
        }
        if waiting && library.is_none() {
            return Err(no_library());
        }
        let failed_fetch = match outcome {
            Ok(copy) => {
                self.keep_fetched(fetch, copy);
                None
            }
            Err(why) if waiting => Some((fetch.entry, why)),
            // Fetched again when its turn comes.
            Err(_) if next_asked && asked_next => {
                if let Some(a) = self.phase.active_mut() {
                    a.next = NextTrack::Declined(fetch.entry);
                }
                return Ok(self.take_events());
            }
            Err(_) => return Ok(self.take_events()),
        };
        if waiting {
            let library = library.ok_or(no_library())?;
            let Phase::Unloaded(u) = &mut self.phase else {
                return Ok(self.take_events());
            };
            let IdleMode::Buffering(reason, wait) = &mut u.mode else {
                return Ok(self.take_events());
            };
            let reason = *reason;
            *wait = Wait::Starting;
            if let Err(error) = self.start_entry(reason, failed_fetch, server, library, true) {
                // Paused where it waits, not buffering for nothing — preserving
                // any track already loaded into the renderer, which settling
                // says.
                self.phase.pause_playing(self.mono());
                return Err(error);
            }
            // Where it is now, should it go down before a frame is heard:
            // another entry, if this one could not be fetched.
            save_player_place(server, self.setup.player_id, self.place())?;
            self.changed();
        } else if joins {
            self.try_prepare_next(server, library);
        }
        Ok(self.take_events())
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
        self.sync(server);
        if self.status() == Status::Buffering && self.phase.fetching() == Some(fetch) {
            self.events.push(PlayerEvent::Failed {
                entry: fetch.entry,
                reason: why,
            });
            if let Phase::Unloaded(u) = &self.phase
                && let IdleMode::Buffering(reason, _) = u.mode
            {
                self.unload_phase(
                    u.position_ms,
                    IdleMode::Paused(Some((reason, Wait::Starting))),
                );
            }
            save_player_place(server, self.setup.player_id, self.place())?;
            self.changed();
        } else if self.phase.next_fetching() == Some(fetch) {
            self.phase.clear_next_fetching();
            let next_asked = self
                .following()
                .and_then(|index| self.queue.get(index))
                .is_some_and(|next| next.entry_id == fetch.entry);
            if next_asked && let Some(a) = self.phase.active_mut() {
                a.next = NextTrack::Declined(fetch.entry);
            }
        }
        Ok(self.take_events())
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

    /// Lets go of the copies fetched. If the entry at `index` is prepared to follow
    /// the current track, the copy it was prepared from is kept, so that starting it
    /// now plays the same file as letting the current track end would.
    fn keep_prepared(&mut self, index: usize) {
        let entry = self.queue.get(index).map(|entry| entry.entry_id);
        let prepared = self.phase.active_mut().and_then(|a| match &mut a.next {
            NextTrack::Loaded(next, .., fetched) if Some(*next) == entry => fetched.take(),
            _ => None,
        });
        self.fetched = prepared.map(|kept| *kept).into_iter().collect();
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
        self.sync(server);
        self.renderer.pause();
        self.recorder.handoff_pause = self
            .taken_at
            .filter(|(id, _)| Some(*id) == self.open_listen())
            .map(|(id, (_, mono))| (id, mono));
        self.leave(server, EndReason::Shutdown);
        if self.current.is_some() {
            let pos = self.position();
            self.unload_phase(pos, IdleMode::Paused(None));
            save_player_place(server, self.setup.player_id, self.place())?;
        }
        Ok(self.take_events())
    }
}

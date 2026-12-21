//! From observations to plays: history derivation for listens, the play
//! rule, and the time a play is dated at. See "Observations and derivation"
//! and "Time and time zones" in docs/internals/history.md.
//!
//! Derivation is a pure function of the observations, the corrections, the
//! listener's zone periods, the current bindings and the policy versions:
//!
//! - **Bind.** A chain takes the binding of the newest active
//!   `set_recording` correction that matches any of its listens
//!   ([`RecordingOverrides`]), including one that names no recording and so
//!   leaves the play unbound. With none, it takes the recording and track of
//!   its first listen's source item, through the item's current placement,
//!   and no placement gives an unbound play.
//! - **Chain.** Listens linked by `continues` are joined when the later one
//!   starts within 24 hours of the end of the earlier one, and a chain is
//!   judged as one: its time from the first listen, its played time
//!   summed.
//! - **Judge.** [`PlayRule`] decides whether a chain counts, and the
//!   outcome follows from that and from how the last listen ended.
//! - **Exclude.** A play with an observation an active `exclude` targets
//!   is marked excluded.
//!
//! Plays another service reported, such as a Last.fm scrobble, are imports
//! ([`Import`]). Each is a play of its own, which counts by the source's
//! verdict and is dated in the listener's zone for that date, except the
//! echo of a play this library sent there itself: it joins that play, matched
//! exactly through the record of what was sent, with no window of time.
//!
//! Lines a player kept of what it played are [`DeviceLine`]s. Each is a play
//! of its own, judged by the position it reached, except one that another
//! log of the same player's holds too, which joins the first. Which Spotify
//! stream and which scrobble are one listen is worked out in
//! [`crate::streams`], where `join` and `split` corrections pin a pair.
//! `set_listener` and `set_clock_offset` corrections are not applied: no
//! call records them.
//!
//! Local dates come from the IANA time zone database built into this crate
//! (jiff's bundled copy), never from the machine's, so a derivation gives
//! the same answer wherever it runs.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use jiff::Timestamp;
use jiff::tz::{TimeZone, TimeZoneDatabase};

use crate::key::{EndpointKey, ListenerKey, ObservationKey, RecordingKey, SourceItemKey, TrackKey};

/// The grouper's version. Grouper 1 joins `continues` chains and groups
/// nothing across sources. Version 2 uses known zones and the full clock
/// difference when dating a chain, and bounds its accumulated play time.
/// Version 3 reads Spotify's streams, and joins a scrobble to the stream it
/// is the report of by the stream matcher, which is part of the grouper: a
/// change to the matcher is a new version, which derives every play again
/// and refuses a dry run made before it. Version 4 pairs same-second
/// returning echoes 1-to-1 per `(endpoint, listen)` across distinct
/// delivered listens.
/// Version 5 joins explicit continuations between players.
/// Version 6 evaluates bounded recording windows on undated counter intervals.
/// Version 7 joins a continuation only to a listen that ended so that it may
/// be continued, never to one played to its end.
pub const GROUPER_VERSION: i64 = 7;

/// How long after the end of a listen one that continues it may start and
/// still be joined to it.
pub const CHAIN_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// A clock skew at or below this is not corrected for: the two clocks are
/// as good as the same.
pub const SKEW_TOLERANCE_MS: i64 = 5_000;

/// How far a time dated by its age from the hub's clock may be off: the
/// time the send took, which is not measured.
pub const HUB_AGE_PRECISION_MS: i64 = 1_000;

/// How far a time a source gives to the second may be off.
pub const SOURCE_SECOND_PRECISION_MS: i64 = 1_000;

/// How far a time dated by the sender's wall clock may be off, once a skew
/// above [`SKEW_TOLERANCE_MS`] has been taken out: the skew that was let
/// stand, and whatever the clock was wrong by when the listen was made.
pub const SERVER_WALL_PRECISION_MS: i64 = SKEW_TOLERANCE_MS;

/// How far a device's clock may be from its host's, both read at one moment,
/// and agree with it.
pub const DEVICE_CLOCK_TOLERANCE_MS: i64 = 60_000;

/// How far a time on a device's wall clock may be off, when the clock was
/// not checked: a device keeps it by itself, for months.
pub const DEVICE_WALL_PRECISION_MS: i64 = 15 * 60 * 1000;

/// The rule that says whether a play counts. See "Observations and
/// derivation" in docs/internals/history.md: the rule is versioned, and a
/// play stores the version that judged it, so a new rule is a rebuild.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayRule {
    /// The version stored on each play it judges.
    pub version: i64,
    /// A track must be longer than this to count at all.
    pub longer_than_ms: i64,
    /// The share of the track that must be played, as a fraction.
    pub share_numerator: i64,
    /// See `share_numerator`.
    pub share_denominator: i64,
    /// Playing this much counts whatever the track's length.
    pub enough_ms: i64,
}

impl PlayRule {
    /// Play rule 1, Last.fm's: the track is over 30 seconds and at least
    /// half of it or 240 seconds was played.
    pub const V1: Self = Self {
        version: 1,
        longer_than_ms: 30_000,
        share_numerator: 1,
        share_denominator: 2,
        enough_ms: 240_000,
    };

    /// Play rule 2: rule 1 for a listen, and a stream with no scrobble
    /// judged by the length its track's finished streams give it
    /// (`streams::judge_alone`).
    pub const V2: Self = Self {
        version: 2,
        ..Self::V1
    };

    /// The rule in force.
    pub const CURRENT: Self = Self::V2;

    /// Whether `played_ms` of a track `track_ms` long counts.
    pub fn counts(&self, played_ms: i64, track_ms: i64) -> bool {
        let share = i128::from(played_ms) * i128::from(self.share_denominator)
            >= i128::from(track_ms) * i128::from(self.share_numerator);
        track_ms > self.longer_than_ms && (share || played_ms >= self.enough_ms)
    }
}

/// Defines an enum whose values are the text the schema writes.
macro_rules! text_enum {
    ($(#[$doc:meta])* $name:ident { $($(#[$vdoc:meta])* $variant:ident => $text:literal,)* }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $($(#[$vdoc])* $variant,)*
        }

        impl $name {
            /// Every value.
            pub const ALL: &[Self] = &[$(Self::$variant,)*];

            /// The value as the schema writes it.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }

            /// The value the schema writes as `text`.
            pub fn parse(text: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|value| value.as_str() == text)
            }
        }
    };
}

text_enum! {
    /// Why a listen began. See "Recording a listen" in
    /// docs/internals/playback.md.
    StartReason {
        /// Someone chose it: play, a skip, or playing again after a stop.
        UserPick => "user_pick",
        /// The track before it ended and the player moved on.
        AutoAdvance => "auto_advance",
        /// Repeat one started the entry again.
        Repeat => "repeat",
        /// Playback carried on after the server restarted.
        Resume => "resume",
    }
}

text_enum! {
    /// Why a listen ended, as the player reports it.
    EndReason {
        /// The track played to its end.
        Finished => "finished",
        /// Skipped forward.
        Next => "next",
        /// Skipped back.
        Previous => "previous",
        /// Another entry of the queue was chosen.
        Jump => "jump",
        /// The queue was replaced.
        Replaced => "replaced",
        /// The entry was taken out of the queue.
        Removed => "removed",
        /// The player was stopped.
        Stopped => "stopped",
        /// The track could not be played on.
        Error => "error",
        /// The output went away in the middle of the track.
        OutputLost => "output_lost",
        /// The server stopped cleanly.
        Shutdown => "shutdown",
        /// The server died, and the next run closed the listen.
        Crash => "crash",
    }
}

text_enum! {
    /// What kind of copy a listen was of.
    CopyKind {
        /// The master file, decoded by the server that played it.
        Master => "master",
        /// A copy made from the master.
        Derived => "derived",
        /// The master file, streamed to the device that rendered it.
        StreamMaster => "stream_master",
        /// A transcode, streamed to the device that rendered it.
        StreamTranscode => "stream_transcode",
    }
}

impl EndReason {
    /// Whether the listener moved on to something else: a play that does
    /// not count and ended this way is a skip.
    pub const fn moved_on(self) -> bool {
        matches!(
            self,
            Self::Next | Self::Previous | Self::Jump | Self::Replaced | Self::Removed
        )
    }

    /// Whether a listen that ended this way is one a later listen may
    /// continue: one cut off by a shutdown, a crash or the output going
    /// away, which playing the entry again carries on, or stopped, as a move
    /// leaves the player it moves from. One played to its end, or left for
    /// another track, is never continued.
    pub const fn continuable(self) -> bool {
        matches!(
            self,
            Self::Shutdown | Self::Crash | Self::OutputLost | Self::Stopped
        )
    }
}

text_enum! {
    /// Why a track was queued.
    ContextKind {
        /// By hand.
        Manual => "manual",
        /// As part of an album.
        Album => "album",
        /// From an artist's page.
        Artist => "artist",
        /// From a playlist.
        Playlist => "playlist",
        /// From a list query.
        Query => "query",
        /// By an agent.
        Agent => "agent",
    }
}

text_enum! {
    /// How a play came into the library.
    EvidenceClass {
        /// A play recorded by an observer.
        Observed => "observed",
        /// A play entered by hand.
        Manual => "manual",
    }
}

text_enum! {
    /// What became of a play.
    Outcome {
        /// It counts.
        Listened => "listened",
        /// It does not count, and the listener moved on.
        Skipped => "skipped",
        /// It does not count, and the listener did not move on.
        Partial => "partial",
        /// Nothing says.
        Unknown => "unknown",
    }
}

text_enum! {
    /// Which clock a play's instant rests on.
    ClockBasis {
        /// Its age, from the hub's own clock.
        HubAge => "hub_age",
        /// The playing server's wall clock, less the measured skew.
        ServerWall => "server_wall",
        /// A device's wall clock.
        DeviceWall => "device_wall",
        /// A device time with an explicit offset.
        DeviceOffset => "device_offset",
        /// A time the source gave in UTC.
        SourceUtc => "source_utc",
        /// No clock.
        None => "none",
    }
}

text_enum! {
    /// Where a zone came from.
    ZoneBasis {
        /// The source knew it.
        Captured => "captured",
        /// The listener's zone for that date.
        Assumed => "assumed",
        /// Only an offset is known.
        OffsetOnly => "offset_only",
        /// None is known.
        None => "none",
    }
}

text_enum! {
    /// Where a play's local date came from.
    CalendarBasis {
        /// The instant, in the play's zone.
        Zone => "zone",
        /// A device's own wall date.
        DeviceWall => "device_wall",
        /// The instant, at an explicit offset.
        Offset => "offset",
        /// None is known.
        None => "none",
    }
}

text_enum! {
    /// What the source's time is the time of.
    TimeAnchor {
        /// The start.
        Start => "start",
        /// The end.
        End => "end",
        /// It has none.
        None => "none",
    }
}

text_enum! {
    /// What decided whether a play counts.
    CountBasis {
        /// The play rule, from the time played.
        PlayRule => "play_rule",
        /// The source's own verdict: it counted the play itself.
        SourceVerdict => "source_verdict",
        /// A device's position at the end.
        DevicePosition => "device_position",
    }
}

text_enum! {
    /// What an observation is to a play.
    Role {
        /// It supplies the time and the outcome: for a chain, its first
        /// listen.
        Primary => "primary",
        /// It supports the play: for a chain, every listen after the first.
        Corroborating => "corroborating",
    }
}

text_enum! {
    /// How an observation that is not a play's primary came to join it.
    Joined {
        /// A listen that carries on the one before it.
        Chain => "chain",
        /// The scrobble a listen of this library's came back as.
        Echo => "echo",
        /// A stream that repeats the one that speaks for the play.
        Repeat => "repeat",
        /// A scrobble joined to a stream by tier A of the stream matcher.
        Start => "start",
        /// By tier B.
        During => "during",
        /// By tier C.
        Renamed => "renamed",
        /// By a correction that joined them.
        Pin => "pin",
    }
}

text_enum! {
    /// What a correction does.
    Verb {
        /// The play does not count.
        Exclude => "exclude",
        /// The plays were another listener's.
        SetListener => "set_listener",
        /// These are not the same listen.
        Split => "split",
        /// These are the same listen.
        Join => "join",
        /// The endpoint's clock was off.
        SetClockOffset => "set_clock_offset",
        /// The targeted observations were of another recording, or of none.
        SetRecording => "set_recording",
        /// Undo another correction.
        Revoke => "revoke",
    }
}

/// The clocks an observation was stamped with when it was sent and taken
/// in. See "Clocks and monotonic age dating" in docs/internals/history.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Received {
    /// The hub's clock when it took the observation in.
    pub received_at_ms: i64,
    /// The sender's monotonic clock at the send.
    pub sent_mono_ms: Option<i64>,
    /// The sender's boot at the send.
    pub sent_boot: Option<[u8; 16]>,
    /// The sender's wall clock less the hub's, measured at the send.
    pub clock_skew_ms: Option<i64>,
}

/// One listen, as derivation reads it: its envelope and its detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listen {
    /// The observation's key.
    pub observation: ObservationKey,
    /// The endpoint that reported it.
    pub endpoint: EndpointKey,
    /// Its key at that endpoint: the listen's ID.
    pub source_key: Vec<u8>,
    /// Whose listen it is, as claimed at ingest.
    pub listener: ListenerKey,
    /// The source item of the file that was heard.
    pub source_item: SourceItemKey,
    /// How it was sent and taken in.
    pub received: Received,
    /// The zone the sender captured at the start, by its IANA name.
    pub zone_name: Option<String>,
    /// The sender's wall clock at the start.
    pub started_at_ms: i64,
    /// The sender's wall clock at the end.
    pub ended_at_ms: i64,
    /// The sender's monotonic clock at the start.
    pub started_mono_ms: i64,
    /// The same clock at the end, when the listen kept it.
    pub ended_mono_ms: Option<i64>,
    /// When this player paused for a move, if shutdown preceded its release.
    pub handoff_mono_ms: Option<i64>,
    /// The boot of the machine that clock counts from.
    pub boot: [u8; 16],
    /// The key of the listen this one resumes, possibly on another player.
    pub continues: Option<Vec<u8>>,
    /// Audio actually rendered.
    pub played_ms: i64,
    /// The track's length.
    pub track_duration_ms: i64,
    /// How it ended.
    pub end_reason: EndReason,
    /// Why it was queued.
    pub context_kind: ContextKind,
    /// What it was queued from, by public ID.
    pub context_uuid: Option<[u8; 16]>,
    /// Whether it was played in a shuffled order.
    pub shuffle: bool,
}

/// One play another service reported: an import record, as derivation
/// reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// The observation's key.
    pub observation: ObservationKey,
    /// The endpoint that reported it.
    pub endpoint: EndpointKey,
    /// Whose play it is, as claimed at ingest.
    pub listener: ListenerKey,
    /// The text-only source item that stands for what it was of.
    pub source_item: SourceItemKey,
    /// When the source dates it, in UTC.
    pub played_at_ms: i64,
    /// The listens whose play this may be the echo of: deliveries this
    /// library sent to the source, recorded before they were sent, and
    /// matched exactly on their time and names, ordered by listen
    /// observation. Empty for a play of the source's own.
    pub echo_of: Vec<ObservationKey>,
    /// Its key at its endpoint, which orders it among ties.
    pub key: Vec<u8>,
    /// The artist and the title, as the source spelled them.
    pub artist: String,
    /// See `artist`.
    pub title: String,
}

/// One of Spotify's streams in force, as derivation reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamImport {
    /// The observation's key.
    pub observation: ObservationKey,
    /// The endpoint that reported it.
    pub endpoint: EndpointKey,
    /// Whose play it is.
    pub listener: ListenerKey,
    /// The source item of its track.
    pub source_item: SourceItemKey,
    /// Its key at its endpoint.
    pub key: Vec<u8>,
    /// The stream as it was kept.
    pub record: ritornel_contract::SpotifyStream,
}

/// Which clock a portable device writes its play log in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogClock {
    /// The player's local wall clock, read in the listener's zone period at
    /// the play's time, or the host's time zone when none covers it.
    Local,
    /// Coordinated Universal Time.
    Utc,
}

impl LogClock {
    /// The SQL / wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Utc => "utc",
        }
    }

    /// Reads the SQL / wire spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "local" => Some(Self::Local),
            "utc" => Some(Self::Utc),
            _ => None,
        }
    }
}

/// One line of a play log, as derivation reads it: one that resolved to a
/// file Ritornel wrote. A line that did not says nothing of what was heard
/// and makes no play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceLine {
    /// The observation's key.
    pub observation: ObservationKey,
    /// The endpoint of the log.
    pub endpoint: EndpointKey,
    /// Whose play it is.
    pub listener: ListenerKey,
    /// The source item of the master the file was made from.
    pub source_item: SourceItemKey,
    /// When the play ended: the device's clock, written as if it were Unix
    /// seconds.
    pub ended_wall_s: Option<i64>,
    /// How far into the track it was then.
    pub position_ms: Option<i64>,
    /// How long the track is, as the device has it.
    pub length_ms: Option<i64>,
    /// When the hub wrote the file: no play of it is earlier.
    pub written_at_ms: i64,
    /// When the line was read, or the file had gone if that was before: no
    /// play of it is later.
    pub read_at_ms: i64,
    /// Which clock this player's log is written in.
    pub log_clock: LogClock,
    /// The raw `(device_clock_at_ms, host_clock_at_ms)` observed when the read ran,
    /// where the device reported a clock.
    pub read_clock: Option<(i64, i64)>,
    /// Whether the log held the same line before, and its time cannot say
    /// which of a copy and a second play this is.
    pub possible_repeat: bool,
    /// The zone of the host that read it, by its IANA name.
    pub host_zone: Option<String>,
}

/// One play counted by a device's play counter, as derivation reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceCounter {
    /// The observation's key.
    pub observation: ObservationKey,
    /// The endpoint of the device.
    pub endpoint: EndpointKey,
    /// Whose play it is.
    pub listener: ListenerKey,
    /// The source item of the master the file was made from.
    pub source_item: SourceItemKey,
    /// Earliest instant the play could have happened, in UTC milliseconds.
    pub not_before_ms: i64,
    /// Latest instant the play could have happened, in UTC milliseconds.
    pub not_after_ms: i64,
}

/// What a source item is bound to now: its current assignment, with the
/// recording read through its redirects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    /// The canonical recording.
    pub recording: RecordingKey,
    /// The appearance the assignment names.
    pub appearance: Option<TrackKey>,
}

/// The zone a listener was in over a range of time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeZonePeriod {
    /// Whose.
    pub listener: ListenerKey,
    /// The zone, by its IANA name.
    pub zone_name: String,
    /// From when, as Unix milliseconds. `None` is open.
    pub from_ms: Option<i64>,
    /// Until when, not included. `None` is open.
    pub to_ms: Option<i64>,
}

/// A time window on one endpoint, optionally narrowed to one source item.
/// Bounds are half-open `[from_ms, to_ms)` compared against the time the
/// observation's own source reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// The endpoint whose observations the window covers.
    pub endpoint: EndpointKey,
    /// Earliest reported instant, inclusive. `None` is open.
    pub from_ms: Option<i64>,
    /// Latest reported instant, exclusive. `None` is open.
    pub to_ms: Option<i64>,
    /// Narrow to observations of this source item, when set.
    pub source_item: Option<SourceItemKey>,
}

/// The time of an observation checked against a [`Window`]: either a single
/// reported instant (`None` if undated) or inclusive bounds
/// `[not_before_ms, not_after_ms]` for an undated play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationWindowTime {
    /// A point instant reported by the source, or `None` when undated.
    At(Option<i64>),
    /// Inclusive bounds `[not_before_ms, not_after_ms]` of an undated play.
    Bounds(i64, i64),
}

impl ObservationWindowTime {
    /// Derives the correction-window comparison time for a stored
    /// `history_observation.kind`, matching `derive`.
    pub fn for_stored_kind(
        kind: &str,
        obs_played_at_ms: Option<i64>,
        play_event_at_ms: Option<i64>,
        play_bounds_ms: Option<(i64, i64)>,
    ) -> Option<Self> {
        Some(match kind {
            "capture" | "scrobble_import" | "stream_import" => Self::At(obs_played_at_ms),
            "device_log" => Self::At(play_event_at_ms),
            "device_counter" => match play_bounds_ms {
                Some((not_before_ms, not_after_ms)) => Self::Bounds(not_before_ms, not_after_ms),
                None => Self::At(play_event_at_ms),
            },
            _ => return None,
        })
    }
}

impl From<Option<i64>> for ObservationWindowTime {
    fn from(at: Option<i64>) -> Self {
        Self::At(at)
    }
}

impl From<i64> for ObservationWindowTime {
    fn from(at: i64) -> Self {
        Self::At(Some(at))
    }
}

impl Window {
    /// Whether an observation reported on `endpoint` for `source_item` with
    /// `reported_at` falls in this window. One with no instant falls only
    /// in a window that is open at both ends; bounded undated intervals match
    /// when completely inside `[from_ms, to_ms)`.
    pub fn matches(
        &self,
        endpoint: EndpointKey,
        source_item: SourceItemKey,
        reported_at: impl Into<ObservationWindowTime>,
    ) -> bool {
        if self.endpoint != endpoint || self.source_item.is_some_and(|item| item != source_item) {
            return false;
        }
        match reported_at.into() {
            ObservationWindowTime::At(at) => {
                self.from_ms
                    .is_none_or(|from| at.is_some_and(|at| at >= from))
                    && self.to_ms.is_none_or(|to| at.is_some_and(|at| at < to))
            }
            ObservationWindowTime::Bounds(not_before_ms, not_after_ms) => {
                let end = not_after_ms.max(not_before_ms);
                self.from_ms.is_none_or(|from| not_before_ms >= from)
                    && self.to_ms.is_none_or(|to| end < to)
            }
        }
    }
}

/// What a `set_recording` correction says its target observations were of:
/// `Some(binding)` binds them to that canonical recording (and optional
/// canonical appearance); `None` leaves them unbound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingOverride {
    /// The binding in force for the matched observations.
    pub binding: Option<Binding>,
}

/// One correction: an observation of its own, with what it targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Correction {
    /// The correction's observation.
    pub observation: ObservationKey,
    /// What it does.
    pub verb: Verb,
    /// The observations it targets: for `revoke`, the corrections it
    /// undoes.
    pub targets: Vec<ObservationKey>,
    /// A target by endpoint and time range, when not listed in `targets`.
    pub window: Option<Window>,
    /// For `set_recording`, the recording override it applies.
    pub recording: Option<RecordingOverride>,
}

/// Everything derivation reads.
#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    /// The listens to derive plays from. A `continues` chain is joined only
    /// if every listen of it is here.
    pub listens: &'a [Listen],
    /// The imports to derive plays from. An echo joins its listen's play
    /// only if that listen is here.
    pub imports: &'a [Import],
    /// The lines of play logs to derive plays from. One joins the same play
    /// in another log only if both are here.
    pub device_lines: &'a [DeviceLine],
    /// Plays counted by a device's play counters. Each makes one undated play
    /// bounded by `[not_before_ms, not_after_ms]`.
    pub device_counters: &'a [DeviceCounter],
    /// The current binding of each source item that has one.
    pub bindings: &'a HashMap<SourceItemKey, Binding>,
    /// Every correction.
    pub corrections: &'a [Correction],
    /// The zones listeners were in.
    pub zone_periods: &'a [TimeZonePeriod],
    /// The play rule in force.
    pub rule: PlayRule,
    /// Spotify's streams in force. A scrobble joins one when the stream
    /// matcher pairs them, and only when both are here.
    pub streams: &'a [StreamImport],
    /// Each track's length as its streams give it, by track URI, for
    /// judging a stream that has no scrobble.
    pub lengths: &'a HashMap<String, i64>,
}

/// A date and an hour on a wall clock somewhere, and the offset from UTC
/// they were read at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    /// The date as YYYYMMDD.
    pub date: i64,
    /// The month and day as MMDD, for "on this day".
    pub month_day: i64,
    /// The hour, 0 to 23.
    pub hour: i64,
    /// The day of the week, 0 for Sunday.
    pub weekday: i64,
    /// The offset from UTC, in minutes.
    pub offset_minutes: i64,
}

/// When a play was, as derivation dates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayTime {
    /// The start, as Unix milliseconds in UTC.
    pub event_at_ms: Option<i64>,
    /// What the source's time is the time of.
    pub anchor: TimeAnchor,
    /// Which clock the instant rests on.
    pub clock_basis: ClockBasis,
    /// How far the instant may be off.
    pub precision_ms: Option<i64>,
    /// The zone the local date is read in.
    pub zone_name: Option<String>,
    /// Where that zone came from.
    pub zone_basis: ZoneBasis,
    /// The local date and hour.
    pub local: Option<LocalTime>,
    /// Where the local date came from.
    pub calendar_basis: CalendarBasis,
    /// What a play with no instant was no earlier than, and no later.
    pub bounds_ms: Option<(i64, i64)>,
}

/// One play, derived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Play {
    /// The observations that support it, the primary first.
    pub observations: Vec<(ObservationKey, Role)>,
    /// Whose play it is.
    pub listener: ListenerKey,
    /// The recording, when the source item is bound.
    pub recording: Option<RecordingKey>,
    /// The appearance, when the binding names one.
    pub appearance: Option<TrackKey>,
    /// The source item of the file that was heard first, or of what an
    /// import names.
    pub source_item: SourceItemKey,
    /// When.
    pub time: PlayTime,
    /// Audio rendered, over the whole chain. Unknown for an import.
    pub played_ms: Option<i64>,
    /// The track's length, where it is known.
    pub track_duration_ms: Option<i64>,
    /// What became of it.
    pub outcome: Outcome,
    /// Whether it counts.
    pub counts: bool,
    /// What decided that.
    pub count_basis: CountBasis,
    /// The version of the rule that judged it.
    pub play_rule_version: i64,
    /// The version of the grouper that formed it.
    pub grouper_version: i64,
    /// Whether an active `exclude` targets one of its observations.
    pub excluded: bool,
    /// Whether this library's own players or devices observed the primary play
    /// (`listen`, `device_log`, `device_counter`).
    pub is_ours: bool,
    /// Why its first listen was queued. Unknown for an import.
    pub context_kind: Option<ContextKind>,
    /// What it was queued from.
    pub context_uuid: Option<[u8; 16]>,
    /// Whether it was played in a shuffled order. Unknown for a scrobble.
    pub shuffle: Option<bool>,
    /// How each observation that is not the primary joined it.
    pub joined: Vec<(ObservationKey, Joined)>,
}

/// The zone database every local date is read from.
fn database() -> &'static TimeZoneDatabase {
    static DATABASE: std::sync::OnceLock<TimeZoneDatabase> = std::sync::OnceLock::new();
    DATABASE.get_or_init(TimeZoneDatabase::bundled)
}

/// The zone of this IANA name, if the database knows it.
fn zone(name: &str) -> Option<TimeZone> {
    database().get(name).ok()
}

/// Whether the zone database knows this IANA name.
pub fn known_zone(name: &str) -> bool {
    zone(name).is_some()
}

/// The instant a day began in a zone: midnight of `date` (YYYYMMDD) there,
/// as Unix milliseconds, or the first instant of the day where midnight was
/// skipped. `None` for a date or a zone there is not.
pub fn start_of_day_ms(date: i64, name: &str) -> Option<i64> {
    let zone = zone(name)?;
    let (year, month, day) = (
        i16::try_from(date / 10_000).ok()?,
        i8::try_from(date / 100 % 100).ok()?,
        i8::try_from(date % 100).ok()?,
    );
    let day = jiff::civil::Date::new(year, month, day).ok()?;
    let start = day.to_zoned_datetime(zone).ok()?.start_of_day().ok()?;
    Some(start.timestamp().as_millisecond())
}

/// Whether a zone says nothing about where its listener was: UTC under any
/// of its names, which is what a server in a container reports when nobody
/// set its zone.
pub fn says_nothing(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let name = name.strip_prefix("etc/").unwrap_or(&name);
    matches!(
        name,
        "utc"
            | "uct"
            | "universal"
            | "zulu"
            | "gmt"
            | "gmt0"
            | "gmt+0"
            | "gmt-0"
            | "greenwich"
            | "unknown"
    )
}

/// The wall clock in the zone `name` at `utc_ms`. `None` when the
/// database does not know the zone, or the instant is out of range.
pub fn local_time(utc_ms: i64, name: &str) -> Option<LocalTime> {
    let zone = zone(name)?;
    let instant = Timestamp::from_millisecond(utc_ms).ok()?;
    let zoned = instant.to_zoned_datetime(zone);
    let date = zoned.date();
    let (year, month, day) = (
        i64::from(date.year()),
        i64::from(date.month()),
        i64::from(date.day()),
    );
    Some(LocalTime {
        date: year * 10_000 + month * 100 + day,
        month_day: month * 100 + day,
        hour: i64::from(zoned.hour()),
        weekday: i64::from(date.weekday().to_sunday_zero_offset()),
        offset_minutes: i64::from(zoned.offset().seconds()) / 60,
    })
}

/// When a listen started, by the hub's reckoning. See "Clocks and monotonic
/// age dating" in docs/internals/history.md.
///
/// Sent in the boot it was heard in, a listen is dated by its age: the
/// hub's clock at receipt less the time the sender's monotonic clock says
/// passed since the start. The sender's wall clock plays no part, so one
/// that is wrong does not matter. Otherwise the sender's wall clock is
/// used, shifted by the skew measured at the send when that is over
/// [`SKEW_TOLERANCE_MS`], which is right only if the clock was wrong by the
/// same amount when the listen was made.
pub fn date_listen(listen: &Listen) -> (i64, ClockBasis, i64) {
    let received = &listen.received;
    if let (Some(boot), Some(sent_mono)) = (received.sent_boot, received.sent_mono_ms)
        && boot == listen.boot
        && sent_mono >= listen.started_mono_ms
    {
        let age = sent_mono.abs_diff(listen.started_mono_ms);
        return (
            received.received_at_ms.saturating_sub_unsigned(age),
            ClockBasis::HubAge,
            HUB_AGE_PRECISION_MS,
        );
    }
    let skew = received.clock_skew_ms.unwrap_or(0);
    let shift = if skew.unsigned_abs() > SKEW_TOLERANCE_MS.unsigned_abs() {
        skew
    } else {
        0
    };
    (
        listen.started_at_ms.saturating_sub(shift),
        ClockBasis::ServerWall,
        SERVER_WALL_PRECISION_MS,
    )
}

/// The zone `listener` was in at `at_ms`, by their zone periods: of those
/// that hold then, the one that began last, which is the most particular.
pub fn assumed_zone(
    listener: ListenerKey,
    at_ms: i64,
    periods: &[TimeZonePeriod],
) -> Option<&TimeZonePeriod> {
    periods
        .iter()
        .filter(|period| {
            period.listener == listener
                && period.from_ms.is_none_or(|from| from <= at_ms)
                && period.to_ms.is_none_or(|to| at_ms < to)
        })
        .max_by_key(|period| (period.from_ms, period.to_ms.map(|to| -to)))
}

/// Prefer a recognised zone from the sender. When it is missing, unknown
/// or UTC, use the listener's zone for that date. A captured UTC is the
/// fallback when the listener has no zone for the date.
fn zone_of(
    listen: &Listen,
    event_at_ms: i64,
    periods: &[TimeZonePeriod],
) -> (Option<String>, ZoneBasis) {
    let captured = listen.zone_name.as_ref().filter(|name| known_zone(name));
    if let Some(captured) = captured
        && !says_nothing(captured)
    {
        return (Some(captured.clone()), ZoneBasis::Captured);
    }
    if let Some(period) = assumed_zone(listen.listener, event_at_ms, periods) {
        return (Some(period.zone_name.clone()), ZoneBasis::Assumed);
    }
    match captured {
        Some(captured) => (Some(captured.clone()), ZoneBasis::Captured),
        None => (None, ZoneBasis::None),
    }
}

/// When an import or a stream was: the time its source gives, `at_ms` in
/// UTC, dated from `anchor` and read in the zone the listener was in then.
/// With no zone known for that date it has an instant and no local date.
fn source_time(
    listener: ListenerKey,
    at_ms: i64,
    anchor: TimeAnchor,
    periods: &[TimeZonePeriod],
) -> PlayTime {
    let zone = assumed_zone(listener, at_ms, periods);
    let local = zone.and_then(|period| local_time(at_ms, &period.zone_name));
    PlayTime {
        event_at_ms: Some(at_ms),
        anchor,
        clock_basis: ClockBasis::SourceUtc,
        precision_ms: Some(SOURCE_SECOND_PRECISION_MS),
        zone_name: zone.map(|period| period.zone_name.clone()),
        zone_basis: if zone.is_some() {
            ZoneBasis::Assumed
        } else {
            ZoneBasis::None
        },
        calendar_basis: if local.is_some() {
            CalendarBasis::Zone
        } else {
            CalendarBasis::None
        },
        local,
        bounds_ms: None,
    }
}

/// When a play whose first listen is `head` was.
fn play_time(head: &Listen, periods: &[TimeZonePeriod]) -> PlayTime {
    let (event_at_ms, clock_basis, precision_ms) = date_listen(head);
    let (zone, zone_basis) = zone_of(head, event_at_ms, periods);
    let local = zone
        .as_deref()
        .and_then(|name| local_time(event_at_ms, name));
    PlayTime {
        event_at_ms: Some(event_at_ms),
        anchor: TimeAnchor::Start,
        clock_basis,
        precision_ms: Some(precision_ms),
        zone_name: zone,
        zone_basis,
        calendar_basis: if local.is_some() {
            CalendarBasis::Zone
        } else {
            CalendarBasis::None
        },
        local,
        bounds_ms: None,
    }
}

/// Maximum track length subtracted when deriving a device play's start time
/// from its end (24 hours), guarding against corrupt log entries pushing
/// timestamps out of JavaScript's safe integer range.
const MAX_DEVICE_ELAPSED_MS: i64 = 24 * 60 * 60 * 1000;

/// The instant a wall clock showed `wall_s`, written as if it were Unix
/// seconds, in the zone `name`. A time the zone's clocks skipped is read as
/// the zone's next, and one they showed twice as the first of the two.
pub fn wall_instant(wall_s: i64, name: &str) -> Option<i64> {
    let civil = Timestamp::from_second(wall_s)
        .ok()?
        .to_zoned_datetime(TimeZone::UTC)
        .datetime();
    let zoned = civil.to_zoned_datetime(zone(name)?).ok()?;
    Some(zoned.timestamp().as_millisecond())
}

/// The candidate UTC instants a wall clock showing `wall_s` in `name` can mean,
/// in preference order (earlier first). A DST fall-back fold yields two
/// instants; an unambiguous time or spring-forward gap yields one (`compatible`).
fn wall_instants(wall_s: i64, name: &str) -> Option<(i64, Option<i64>)> {
    let civil = Timestamp::from_second(wall_s)
        .ok()?
        .to_zoned_datetime(TimeZone::UTC)
        .datetime();
    let ambiguous = zone(name)?.to_ambiguous_zoned_datetime(civil);
    match ambiguous.offset() {
        jiff::tz::AmbiguousOffset::Fold { .. } => {
            let earlier = ambiguous
                .clone()
                .earlier()
                .ok()?
                .timestamp()
                .as_millisecond();
            let later = ambiguous.later().ok()?.timestamp().as_millisecond();
            Some((earlier, (later != earlier).then_some(later)))
        }
        jiff::tz::AmbiguousOffset::Unambiguous { .. } | jiff::tz::AmbiguousOffset::Gap { .. } => {
            let at = ambiguous.compatible().ok()?.timestamp().as_millisecond();
            Some((at, None))
        }
    }
}

/// The instant a device's clock says, interpreted under `clock`, together with
/// the listener's or host's IANA zone where one is known.
///
/// Under [`LogClock::Local`], each candidate listener zone period is validated
/// so that the resulting UTC instant actually falls within that period (and is
/// selected by [`assumed_zone`] for that instant), testing both instants of a
/// DST fall-back fold (earlier first) and falling back to `host_zone` when no
/// listener period matches. Under [`LogClock::Utc`], `wall_s` is already Unix
/// seconds and the zone is used only for local calendar fields.
pub fn device_instant(
    listener: ListenerKey,
    clock: LogClock,
    wall_s: i64,
    host_zone: Option<&str>,
    periods: &[TimeZonePeriod],
) -> Option<(i64, Option<String>)> {
    let near = wall_s.checked_mul(1000)?;
    match clock {
        LogClock::Utc => {
            let zone = assumed_zone(listener, near, periods)
                .map(|period| period.zone_name.as_str())
                .into_iter()
                .chain(host_zone)
                .find(|name| known_zone(name))
                .map(str::to_owned);
            Some((near, zone))
        }
        LogClock::Local => {
            // Try candidate periods for this listener in the same priority order
            // as `assumed_zone` (latest `from_ms` first) and accept the first
            // whose converted UTC instant actually resolves back to that period.
            let mut candidates: Vec<&TimeZonePeriod> = periods
                .iter()
                .filter(|period| period.listener == listener && known_zone(&period.zone_name))
                .collect();
            candidates.sort_by_key(|period| std::cmp::Reverse(period.from_ms.unwrap_or(i64::MIN)));
            for period in candidates {
                let Some((first, second)) = wall_instants(wall_s, &period.zone_name) else {
                    continue;
                };
                for at in std::iter::once(first).chain(second) {
                    if assumed_zone(listener, at, periods) == Some(period) {
                        return Some((at, Some(period.zone_name.clone())));
                    }
                }
            }
            let name = host_zone.filter(|name| known_zone(name))?;
            Some((wall_instant(wall_s, name)?, Some(name.to_owned())))
        }
    }
}

/// The signed skew (`interpreted_device_ms - host_ms`) between a device's raw
/// clock reading and the host's Unix clock under `clock`.
///
/// Uses `host_ms` (exact UTC) to select the listener's zone period and to
/// disambiguate a DST fall-back repeated hour under [`LogClock::Local`]. A
/// nonexistent spring-forward gap wall time is compared directly against the
/// host's local wall-clock face so a clock stuck on standard time never passes.
/// Returns `None` when `clock` is [`LogClock::Local`] and no time zone is
/// known to interpret `device_ms`, or on integer overflow.
pub fn device_clock_skew_ms(
    listener: ListenerKey,
    clock: LogClock,
    device_ms: i64,
    host_ms: i64,
    host_zone: Option<&str>,
    periods: &[TimeZonePeriod],
) -> Option<i64> {
    match clock {
        LogClock::Utc => device_ms.checked_sub(host_ms),
        LogClock::Local => {
            let zone_name = assumed_zone(listener, host_ms, periods)
                .map(|period| period.zone_name.as_str())
                .into_iter()
                .chain(host_zone)
                .find(|name| known_zone(name))?;
            let tz = zone(zone_name)?;
            let sub_ms = device_ms.rem_euclid(1000);
            let wall_s = device_ms.div_euclid(1000);
            let civil = Timestamp::from_second(wall_s)
                .ok()?
                .to_zoned_datetime(TimeZone::UTC)
                .datetime();
            let ambiguous = tz.to_ambiguous_zoned_datetime(civil);
            match ambiguous.offset() {
                jiff::tz::AmbiguousOffset::Fold { .. } => {
                    let near = host_ms.saturating_sub(sub_ms);
                    let earlier = ambiguous
                        .clone()
                        .earlier()
                        .ok()?
                        .timestamp()
                        .as_millisecond();
                    let later = ambiguous.later().ok()?.timestamp().as_millisecond();
                    let at = if later.abs_diff(near) < earlier.abs_diff(near) {
                        later
                    } else {
                        earlier
                    };
                    at.checked_add(sub_ms)?.checked_sub(host_ms)
                }
                jiff::tz::AmbiguousOffset::Unambiguous { .. } => {
                    let at = ambiguous.compatible().ok()?.timestamp().as_millisecond();
                    at.checked_add(sub_ms)?.checked_sub(host_ms)
                }
                jiff::tz::AmbiguousOffset::Gap { .. } => {
                    let host_ts = Timestamp::from_millisecond(host_ms).ok()?;
                    let host_offset_ms =
                        i64::from(tz.to_offset(host_ts).seconds()).checked_mul(1000)?;
                    let host_wall_ms = host_ms.checked_add(host_offset_ms)?;
                    device_ms.checked_sub(host_wall_ms)
                }
            }
        }
    }
}

/// Whether a device's raw clock reading agrees with the host's clock within
/// [`DEVICE_CLOCK_TOLERANCE_MS`] under `clock`.
///
/// Returns `None` when the reading cannot be interpreted (such as a `local`
/// clock with no known time zone).
pub fn clock_agrees(
    listener: ListenerKey,
    clock: LogClock,
    device_ms: i64,
    host_ms: i64,
    host_zone: Option<&str>,
    periods: &[TimeZonePeriod],
) -> Option<bool> {
    let skew = device_clock_skew_ms(listener, clock, device_ms, host_ms, host_zone, periods)?;
    Some(skew.unsigned_abs() <= DEVICE_CLOCK_TOLERANCE_MS.unsigned_abs())
}

/// Which clocks are accepted when deciding whether a play may be scrobbled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrobbleClockScope {
    /// Only clocks proved against the hub (`hub_age`, or `device_wall` whose
    /// player is actively scrobbling and whose read clock agreed).
    Trusted,
    /// Also allows `server_wall` and unverified `device_wall` (used when
    /// releasing a post-restore hold on older plays).
    OrWall,
}

/// What a device log read's reported clock checked out as against the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceClockCheck {
    /// No clock was reported at read time, or it agreed with the host.
    Ok,
    /// The reported clock disagreed with the host, or the device is missing.
    Wrong,
    /// The log uses local wall time and no time zone could interpret it.
    Uncheckable,
}

/// One device log read's clock reading for domain verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceReadClock<'a> {
    /// The listener whose zone periods interpret a `local` log clock.
    pub listener: ListenerKey,
    /// Whether the device writes `utc` or `local` log timestamps.
    pub log_clock: LogClock,
    /// `(device_clock_at_ms, host_clock_at_ms)` observed when the log was read.
    pub read_clock: Option<(i64, i64)>,
    /// The host's IANA time zone when read, if known.
    pub host_zone: Option<&'a str>,
}

/// Evaluates whether a device read's clock allows scrobbling its plays.
pub fn device_read_clock_check(
    read: DeviceReadClock<'_>,
    periods: &[TimeZonePeriod],
) -> DeviceClockCheck {
    let Some((device_ms, host_ms)) = read.read_clock else {
        return DeviceClockCheck::Ok;
    };
    match clock_agrees(
        read.listener,
        read.log_clock,
        device_ms,
        host_ms,
        read.host_zone,
        periods,
    ) {
        Some(true) => DeviceClockCheck::Ok,
        Some(false) => DeviceClockCheck::Wrong,
        None => DeviceClockCheck::Uncheckable,
    }
}

/// Everything the domain needs to decide if a play is eligible to scrobble.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrobbleEligibilityInput {
    /// Stored `play_event.is_ours` (led by `listen`, `device_log`, or
    /// `device_counter`).
    pub is_ours: bool,
    /// Whether the play counts under the play rule / source verdict.
    pub counts: bool,
    /// Whether an active `exclude` targets any observation of the play.
    pub excluded: bool,
    /// How the play entered the library.
    pub evidence_class: EvidenceClass,
    /// Whether the play is bound to a recording.
    pub has_recording: bool,
    /// Whether the bound recording/track has both non-null artist and title.
    pub has_artist_and_title: bool,
    /// The play's derived start instant (`None` if undated).
    pub event_at_ms: Option<i64>,
    /// Which clock `event_at_ms` rests on.
    pub clock_basis: ClockBasis,
    /// For `device_wall` plays, whether the device is `ready`, `read_plays`,
    /// and `scrobble_plays`.
    pub device_scrobbles: bool,
    /// For `device_wall` plays, the result of [`device_read_clock_check`].
    pub device_clock: DeviceClockCheck,
}

/// Why a play is not eligible to be sent to an external scrobble service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrobbleIneligibleReason {
    /// Led by an outside import or stream rather than our own players/devices.
    NotOurs,
    /// Has no derived start timestamp.
    Undated,
    /// Did not meet the play rule or device threshold.
    DoesNotCount,
    /// Excluded by a correction.
    Excluded,
    /// Device scrobbling is off or the device is not ready.
    DeviceScrobblingOff,
    /// The device's reported clock disagreed with the host.
    DeviceClockWrong,
    /// The device's local clock could not be checked without a time zone.
    DeviceClockUncheckable,
    /// Clock basis is not trusted under the requested [`ScrobbleClockScope`].
    UntrustedClock,
    /// Not an observed play.
    NotObserved,
    /// No recording is bound.
    Unbound,
    /// Bound track or recording lacks an artist or title.
    MissingNames,
}

/// Decides whether a play is eligible to scrobble under `scope`, returning its
/// derived start instant on success.
pub fn scrobble_eligibility(
    input: &ScrobbleEligibilityInput,
    scope: ScrobbleClockScope,
) -> Result<i64, ScrobbleIneligibleReason> {
    if !input.is_ours {
        return Err(ScrobbleIneligibleReason::NotOurs);
    }
    let at_ms = input.event_at_ms.ok_or(ScrobbleIneligibleReason::Undated)?;
    if !input.counts {
        return Err(ScrobbleIneligibleReason::DoesNotCount);
    }
    if input.excluded {
        return Err(ScrobbleIneligibleReason::Excluded);
    }
    match (scope, input.clock_basis) {
        (_, ClockBasis::HubAge) => {}
        (ScrobbleClockScope::Trusted, ClockBasis::DeviceWall) => {
            if !input.device_scrobbles {
                return Err(ScrobbleIneligibleReason::DeviceScrobblingOff);
            }
            match input.device_clock {
                DeviceClockCheck::Ok => {}
                DeviceClockCheck::Wrong => return Err(ScrobbleIneligibleReason::DeviceClockWrong),
                DeviceClockCheck::Uncheckable => {
                    return Err(ScrobbleIneligibleReason::DeviceClockUncheckable);
                }
            }
        }
        (ScrobbleClockScope::OrWall, ClockBasis::ServerWall | ClockBasis::DeviceWall) => {}
        _ => return Err(ScrobbleIneligibleReason::UntrustedClock),
    }
    if input.evidence_class != EvidenceClass::Observed {
        return Err(ScrobbleIneligibleReason::NotObserved);
    }
    if !input.has_recording {
        return Err(ScrobbleIneligibleReason::Unbound);
    }
    if !input.has_artist_and_title {
        return Err(ScrobbleIneligibleReason::MissingNames);
    }
    Ok(at_ms)
}

/// Inputs to decide [`ritornel_contract::DeviceDelivery`] for a listed device play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceDeliveryInput<'a> {
    pub state: Option<&'a str>,
    pub matched: bool,
    pub has_artist_and_title: bool,
    pub at_ms: Option<i64>,
    pub clock_check: DeviceClockCheck,
    pub scrobbles: bool,
    pub sending_from_ms: Option<i64>,
    pub excluded: bool,
    pub now_ms: i64,
    pub send_within_ms: i64,
}

/// Decides what became of a listed device play with respect to scrobbling.
pub fn device_delivery_verdict(
    input: &DeviceDeliveryInput<'_>,
) -> ritornel_contract::DeviceDelivery {
    use ritornel_contract::{DeviceDelivery as Out, DeviceNotSent as NotSent};
    let not_sent = |why| Out::NotSent { why };

    match input.state {
        Some("pending") if input.excluded => return Out::Withdrawn,
        Some("pending") => return Out::Pending,
        Some("sending") => return Out::Sending,
        Some("accepted") => return Out::Accepted,
        Some("ignored") => return Out::Ignored,
        Some("refused") => return Out::Refused,
        Some("unknown") => return Out::Unknown,
        Some("withdrawn") => return Out::Withdrawn,
        _ => {}
    }
    if !input.matched {
        return not_sent(NotSent::Unmatched);
    }
    let Some(at) = input.at_ms else {
        return not_sent(NotSent::Undated);
    };
    match input.clock_check {
        DeviceClockCheck::Ok => {}
        DeviceClockCheck::Wrong => return not_sent(NotSent::ClockWrong),
        DeviceClockCheck::Uncheckable => return not_sent(NotSent::Undated),
    }
    match input.sending_from_ms {
        Some(from_ms) if input.scrobbles && at >= from_ms => {}
        _ => return not_sent(NotSent::ScrobblingOff),
    }
    if at < input.now_ms - input.send_within_ms {
        return not_sent(NotSent::TooOld);
    }
    if input.excluded {
        return Out::Withdrawn;
    }
    if !input.has_artist_and_title {
        return not_sent(NotSent::Unmatched);
    }
    Out::Pending
}

/// When a device play started, worked out from its believed end instant less
/// `min(position, length)` (clamped to `0..=24h`; returns `end_ms` when
/// `length_ms` is absent so an uncapped position cannot corrupt the timestamp).
pub fn device_start_ms(end_ms: i64, position_ms: Option<i64>, length_ms: Option<i64>) -> i64 {
    let elapsed = match (position_ms, length_ms) {
        (Some(position), Some(length)) => {
            position.max(0).min(length.clamp(0, MAX_DEVICE_ELAPSED_MS))
        }
        _ => 0,
    };
    end_ms.saturating_sub(elapsed)
}

/// When the play a log's line tells of ended, if its time can be trusted:
/// no earlier than the file was written, and no later than the line was
/// read. A clock that fell back does not pass.
pub fn date_line(line: &DeviceLine, periods: &[TimeZonePeriod]) -> Option<(i64, Option<String>)> {
    let wall_s = line.ended_wall_s?;
    let (at, zone) = device_instant(
        line.listener,
        line.log_clock,
        wall_s,
        line.host_zone.as_deref(),
        periods,
    )?;
    (line.written_at_ms..=line.read_at_ms)
        .contains(&at)
        .then_some((at, zone))
}

/// When a line's play was. Bounds are checked on the end instant as the device
/// logged it; the play's instant is then worked out as `end - min(position, length)`
/// with `anchor = End`. Because position is playback position rather than true
/// elapsed time, seeks or resumes shift the derived start by up to the track's
/// length; `precision_ms` reflects the clock's tolerance.
fn line_time(line: &DeviceLine, periods: &[TimeZonePeriod]) -> PlayTime {
    let Some((end, end_zone)) = date_line(line, periods) else {
        return PlayTime {
            event_at_ms: None,
            anchor: TimeAnchor::None,
            clock_basis: ClockBasis::None,
            precision_ms: None,
            zone_name: None,
            zone_basis: ZoneBasis::None,
            local: None,
            calendar_basis: CalendarBasis::None,
            bounds_ms: Some((line.written_at_ms, line.read_at_ms)),
        };
    };
    let start = device_start_ms(end, line.position_ms, line.length_ms);
    let zone = match line.log_clock {
        LogClock::Local => end_zone,
        LogClock::Utc => assumed_zone(line.listener, start, periods)
            .map(|period| period.zone_name.as_str())
            .into_iter()
            .chain(line.host_zone.as_deref())
            .find(|name| known_zone(name))
            .map(str::to_owned),
    };
    let local = zone.as_deref().and_then(|name| local_time(start, name));
    let agreed = line.read_clock.and_then(|(device_ms, host_ms)| {
        clock_agrees(
            line.listener,
            line.log_clock,
            device_ms,
            host_ms,
            line.host_zone.as_deref(),
            periods,
        )
    });
    PlayTime {
        event_at_ms: Some(start),
        anchor: TimeAnchor::End,
        clock_basis: ClockBasis::DeviceWall,
        precision_ms: Some(if agreed == Some(true) {
            DEVICE_CLOCK_TOLERANCE_MS
        } else {
            DEVICE_WALL_PRECISION_MS
        }),
        zone_basis: if zone.is_some() {
            ZoneBasis::Assumed
        } else {
            ZoneBasis::None
        },
        calendar_basis: match (local.is_some(), line.log_clock) {
            (true, LogClock::Local) => CalendarBasis::DeviceWall,
            (true, LogClock::Utc) => CalendarBasis::Zone,
            (false, _) => CalendarBasis::None,
        },
        zone_name: zone,
        local,
        bounds_ms: None,
    }
}

/// The corrections that are active: a correction is active unless an active
/// `revoke` targets it, so revoking a revoke restores what it revoked. A
/// revoke can only name a correction that exists before it, so going from
/// the newest down settles each one before anything it could undo.
pub fn active_corrections(corrections: &[Correction]) -> BTreeSet<ObservationKey> {
    let mut by_newest: Vec<&Correction> = corrections.iter().collect();
    by_newest.sort_by_key(|correction| std::cmp::Reverse(correction.observation));
    let mut revoked = BTreeSet::new();
    let mut active = BTreeSet::new();
    for correction in by_newest {
        if revoked.contains(&correction.observation) {
            continue;
        }
        active.insert(correction.observation);
        if correction.verb == Verb::Revoke {
            revoked.extend(correction.targets.iter().copied());
        }
    }
    active
}

/// The observations that active `exclude` corrections target.
pub fn excluded(corrections: &[Correction]) -> BTreeSet<ObservationKey> {
    let active = active_corrections(corrections);
    corrections
        .iter()
        .filter(|correction| correction.verb == Verb::Exclude)
        .filter(|correction| active.contains(&correction.observation))
        .flat_map(|correction| correction.targets.iter().copied())
        .collect()
}

/// Active `set_recording` corrections, newest first, so the first match
/// wins.
pub fn active_recording_overrides(corrections: &[Correction]) -> Vec<&Correction> {
    let active = active_corrections(corrections);
    let mut overrides: Vec<&Correction> = corrections
        .iter()
        .filter(|correction| {
            correction.verb == Verb::SetRecording
                && correction.recording.is_some()
                && active.contains(&correction.observation)
        })
        .collect();
    overrides.sort_by_key(|correction| std::cmp::Reverse(correction.observation));
    overrides
}

/// Indexed active `set_recording` overrides: O(1) lookup for explicit
/// observation targets, plus active window corrections newest first.
#[derive(Debug)]
pub struct RecordingOverrides<'a> {
    by_target: HashMap<ObservationKey, (ObservationKey, RecordingOverride)>,
    windows: Vec<&'a Correction>,
}

impl<'a> RecordingOverrides<'a> {
    /// Builds the lookup index once from all corrections.
    pub fn build(corrections: &'a [Correction]) -> Self {
        let overrides = active_recording_overrides(corrections);
        let mut by_target: HashMap<ObservationKey, (ObservationKey, RecordingOverride)> =
            HashMap::new();
        let mut windows = Vec::new();
        for correction in overrides {
            let Some(chosen) = correction.recording else {
                continue;
            };
            // `overrides` is sorted newest first, so the first entry for a
            // target wins.
            for &target in &correction.targets {
                by_target
                    .entry(target)
                    .or_insert((correction.observation, chosen));
            }
            if correction.window.is_some() {
                windows.push(correction);
            }
        }
        Self { by_target, windows }
    }

    pub fn is_empty(&self) -> bool {
        self.by_target.is_empty() && self.windows.is_empty()
    }

    /// The newest active `set_recording` correction that matches an
    /// observation, returning `(correction_observation_id, override)`.
    pub fn for_observation(
        &self,
        observation: ObservationKey,
        endpoint: EndpointKey,
        source_item: SourceItemKey,
        reported_at: impl Into<ObservationWindowTime>,
    ) -> Option<(ObservationKey, RecordingOverride)> {
        let reported_at = reported_at.into();
        let mut best = self.by_target.get(&observation).copied();
        for correction in &self.windows {
            if best.is_some_and(|(best_id, _)| best_id >= correction.observation) {
                break;
            }
            if correction
                .window
                .is_some_and(|window| window.matches(endpoint, source_item, reported_at))
                && let Some(chosen) = correction.recording
            {
                best = Some((correction.observation, chosen));
                break;
            }
        }
        best
    }
}

/// One observation belonging to an already-derived play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredPlayMember {
    pub observation: ObservationKey,
    pub endpoint: EndpointKey,
    pub source_item: Option<SourceItemKey>,
    pub window_time: ObservationWindowTime,
    pub primary: bool,
    pub device_log: bool,
    pub joined_repeat: bool,
}

/// Whether a derived play's stored `(recording, appearance)` disagrees with
/// what [`derive()`] produces from current `bindings` and `overrides`.
pub fn play_binding_stale<'a>(
    stored: Option<Binding>,
    play_source_item: Option<SourceItemKey>,
    members: &[StoredPlayMember],
    overrides: &RecordingOverrides<'a>,
    mut binding_of: impl FnMut(SourceItemKey) -> Option<Binding>,
) -> bool {
    let mut primary_override: Option<ObservationKey> = None;
    let mut primary_log_expected: Option<Option<Binding>> = None;
    let mut first_repeat_rec: Option<Option<RecordingKey>> = None;
    let mut chosen_override: Option<(ObservationKey, RecordingOverride)> = None;

    for m in members {
        let overridden = m.source_item.and_then(|item| {
            overrides.for_observation(m.observation, m.endpoint, item, m.window_time)
        });
        let mut resolved = || {
            overridden.map_or_else(
                || m.source_item.and_then(&mut binding_of),
                |(_, c)| c.binding,
            )
        };
        if m.primary && m.device_log {
            primary_override = overridden.map(|(id, _)| id);
            primary_log_expected = Some(resolved());
        } else if m.joined_repeat && m.device_log {
            let rec = resolved().map(|b| b.recording);
            match first_repeat_rec {
                None => first_repeat_rec = Some(rec),
                Some(first) if first != rec => return true,
                Some(_) => {}
            }
        } else if let Some((corr_id, chosen)) = overridden
            && chosen_override.is_none_or(|(best_id, _)| corr_id > best_id)
        {
            chosen_override = Some((corr_id, chosen));
        }
    }

    let expected = if let Some(primary_expected) = primary_log_expected {
        if first_repeat_rec.is_some_and(|rep| rep != primary_expected.map(|b| b.recording)) {
            return true;
        }
        match chosen_override {
            Some((id, chosen)) if primary_override.is_none_or(|pid| id > pid) => chosen.binding,
            _ => primary_expected,
        }
    } else {
        match chosen_override {
            Some((_, chosen)) => chosen.binding,
            None => play_source_item.and_then(&mut binding_of),
        }
    };
    stored != expected
}

/// When a listen began and ended, on a timeline that does not take the
/// sender's wall clock at its word: its date ([`date_listen`]), and that
/// date plus how long it lasted by its monotonic clock, or by its wall
/// clock where it did not keep the monotonic clock's end.
fn span(listen: &Listen) -> (i64, i64) {
    let (start, _, _) = date_listen(listen);
    let lasted = match listen.ended_mono_ms {
        Some(end) => end.saturating_sub(listen.started_mono_ms),
        None => listen.ended_at_ms.saturating_sub(listen.started_at_ms),
    };
    (start, start.saturating_add(lasted.max(0)))
}

/// How long after `earlier` ended `later` began, and how far the two
/// clocks it was measured on can be out: the time the machine's monotonic
/// clock counted between them when both were heard in one boot and the
/// first kept its end, which is exact; otherwise the time between their
/// spans, which is as good as their dates.
fn gap(earlier: &Listen, later: &Listen) -> (i64, i64) {
    if earlier.endpoint == later.endpoint
        && earlier.boot == later.boot
        && let Some(end) = earlier.ended_mono_ms
    {
        return (later.started_mono_ms.saturating_sub(end), 0);
    }
    let ((started, mut ended), (began, _)) = (span(earlier), span(later));
    if earlier.endpoint != later.endpoint
        && earlier.end_reason == EndReason::Shutdown
        && let Some(pause) = earlier.handoff_mono_ms
        && let Some(end) = earlier.ended_mono_ms
        && (earlier.started_mono_ms..=end).contains(&pause)
    {
        ended = started.saturating_add(pause.saturating_sub(earlier.started_mono_ms));
    }
    (began.saturating_sub(ended), SKEW_TOLERANCE_MS)
}

/// What decides which of two listens is the earlier: when it began, on
/// the timeline of [`span`], then the key.
fn order(listen: &Listen) -> (i64, &[u8]) {
    (span(listen).0, listen.source_key.as_slice())
}

/// The listens joined into chains, each as indexes into `listens`, first
/// listen first. Chains are in the order of their first listen's
/// observation.
///
/// A listen joins the one it continues on the same endpoint, or on a different
/// endpoint for the same listener, when the earlier listen ended so that it
/// may be continued ([`EndReason::continuable`]), no later than it began and
/// at most
/// [`CHAIN_WINDOW_MS`] before: by the monotonic clock when both were heard
/// in one boot, and otherwise by their dates, within what those dates can
/// be out. The sender's wall clock decides none of it, so a clock set back
/// or forward between two listens neither splits a chain nor joins one. Of
/// two listens that continue the same one, the earlier joins and the other
/// begins a chain of its own. Listens that continue one another round in a
/// loop, which only bad keys can make, are cut before the earliest of
/// them. Every rule looks only at the listens, never at the order they
/// arrived in.
pub fn chains(listens: &[Listen]) -> Vec<Vec<usize>> {
    let by_key: HashMap<(EndpointKey, &[u8]), usize> = listens
        .iter()
        .enumerate()
        .map(|(index, listen)| ((listen.endpoint, listen.source_key.as_slice()), index))
        .collect();
    // IDs are minted by players. Keep endpoint-local identity when available,
    // and only follow a key across endpoints when its owner is unambiguous.
    let mut across = HashMap::new();
    for (index, listen) in listens.iter().enumerate() {
        across
            .entry((listen.listener, listen.source_key.as_slice()))
            .and_modify(|candidate| *candidate = None)
            .or_insert(Some(index));
    }
    // The successor each listen keeps, by the earliest claimant.
    let mut next: BTreeMap<usize, usize> = BTreeMap::new();
    let mut has_previous = vec![false; listens.len()];
    let mut claimants: Vec<(usize, usize)> = listens
        .iter()
        .enumerate()
        .filter_map(|(index, listen)| {
            let key = listen.continues.as_deref()?;
            let previous = by_key
                .get(&(listen.endpoint, key))
                .copied()
                .or_else(|| across.get(&(listen.listener, key)).copied().flatten())?;
            let earlier = listens.get(previous)?;
            let (after, slack) = gap(earlier, listen);
            let joins = previous != index
                && earlier.end_reason.continuable()
                && after >= -slack
                && after <= CHAIN_WINDOW_MS;
            joins.then_some((previous, index))
        })
        .collect();
    claimants.sort_by_key(|(_, index)| listens.get(*index).map(order));
    let mut previous_of: BTreeMap<usize, usize> = BTreeMap::new();
    for (previous, index) in claimants {
        if let std::collections::btree_map::Entry::Vacant(slot) = next.entry(previous) {
            slot.insert(index);
            previous_of.insert(index, previous);
            if let Some(flag) = has_previous.get_mut(index) {
                *flag = true;
            }
        }
    }
    // Each listen has one successor and one predecessor at most, so what
    // no chain reaches from a listen without a predecessor is a loop. Each
    // loop is cut before its earliest listen, which begins its chain.
    let mut reached = vec![false; listens.len()];
    for start in 0..listens.len() {
        if !has_previous.get(start).copied().unwrap_or(false) {
            let mut at = Some(start);
            while let Some(index) = at {
                if let Some(seen) = reached.get_mut(index) {
                    *seen = true;
                }
                at = next.get(&index).copied();
            }
        }
    }
    for start in 0..listens.len() {
        if reached.get(start).copied().unwrap_or(true) {
            continue;
        }
        let mut members = vec![start];
        let mut at = next.get(&start).copied();
        while let Some(index) = at.filter(|index| *index != start) {
            members.push(index);
            at = next.get(&index).copied();
        }
        let earliest = members
            .iter()
            .copied()
            .min_by_key(|index| listens.get(*index).map(order));
        if let Some(earliest) = earliest {
            if let Some(previous) = previous_of.remove(&earliest) {
                next.remove(&previous);
            }
            if let Some(flag) = has_previous.get_mut(earliest) {
                *flag = false;
            }
        }
        for member in members {
            if let Some(seen) = reached.get_mut(member) {
                *seen = true;
            }
        }
    }
    let mut heads: Vec<usize> = (0..listens.len())
        .filter(|index| !has_previous.get(*index).copied().unwrap_or(false))
        .collect();
    heads.sort_by_key(|index| listens.get(*index).map(|listen| listen.observation));
    heads
        .into_iter()
        .map(|head| {
            let mut chain = vec![head];
            let mut at = head;
            while let Some(&following) = next.get(&at) {
                chain.push(following);
                at = following;
            }
            chain
        })
        .collect()
}

/// Judges a chain whose listens played `played_ms` of a track `track_ms`
/// long, and whose last listen ended for `ended`.
pub fn judge(rule: &PlayRule, played_ms: i64, track_ms: i64, ended: EndReason) -> (bool, Outcome) {
    let counts = rule.counts(played_ms, track_ms);
    let outcome = if counts {
        Outcome::Listened
    } else if ended.moved_on() {
        Outcome::Skipped
    } else {
        Outcome::Partial
    };
    (counts, outcome)
}

/// Pairs returning echo imports with their delivered listens 1-to-1 per
/// `(endpoint, listen)`, deterministically.
///
/// Non-excluded imports are visited before excluded imports (each group in
/// ascending observation order) so an active scrobble takes precedence over
/// an excluded duplicate (such as a `shifted_read` exclusion) competing for
/// the same listen, while an exclude targeting a listen's only echo still
/// joins and excludes that play. Each import's candidate listens are visited
/// in ascending observation order, taking a free candidate directly before
/// trying an augmenting path so earlier imports keep their earliest listen
/// whenever a distinct listen is free while asymmetric name matches still
/// achieve a maximum pairing.
fn pair_echoes(
    imports: &[&Import],
    by_listen: &HashMap<ObservationKey, usize>,
    excluded: &BTreeSet<ObservationKey>,
) -> HashMap<ObservationKey, usize> {
    let candidates: Vec<Vec<(EndpointKey, ObservationKey)>> = imports
        .iter()
        .map(|import| {
            let mut list: Vec<(EndpointKey, ObservationKey)> = import
                .echo_of
                .iter()
                .copied()
                .filter(|listen| by_listen.contains_key(listen))
                .map(|listen| (import.endpoint, listen))
                .collect();
            list.sort_unstable();
            list.dedup();
            list
        })
        .collect();

    let mut matched_left: HashMap<(EndpointKey, ObservationKey), usize> = HashMap::new();

    fn augment(
        u: usize,
        candidates: &[Vec<(EndpointKey, ObservationKey)>],
        seen: &mut BTreeSet<(EndpointKey, ObservationKey)>,
        matched_left: &mut HashMap<(EndpointKey, ObservationKey), usize>,
    ) -> bool {
        let Some(adj) = candidates.get(u) else {
            return false;
        };
        for &right in adj {
            if !matched_left.contains_key(&right) && seen.insert(right) {
                matched_left.insert(right, u);
                return true;
            }
        }
        for &right in adj {
            if !seen.insert(right) {
                continue;
            }
            if let Some(prev) = matched_left.get(&right).copied()
                && augment(prev, candidates, seen, matched_left)
            {
                matched_left.insert(right, u);
                return true;
            }
        }
        false
    }

    let order = (0..imports.len())
        .filter(|&u| {
            imports
                .get(u)
                .is_some_and(|i| !excluded.contains(&i.observation))
        })
        .chain((0..imports.len()).filter(|&u| {
            imports
                .get(u)
                .is_some_and(|i| excluded.contains(&i.observation))
        }));
    for u in order {
        if candidates.get(u).is_some_and(|list| !list.is_empty()) {
            let mut seen = BTreeSet::new();
            augment(u, &candidates, &mut seen, &mut matched_left);
        }
    }

    matched_left
        .into_iter()
        .filter_map(|((_, listen), u)| {
            let import = imports.get(u)?;
            let play = *by_listen.get(&listen)?;
            Some((import.observation, play))
        })
        .collect()
}

/// Derives the plays of these listens and imports: one play for each chain,
/// in the order of each chain's first observation, then one for each import
/// that is not an echo of one of those plays, in the order of their
/// observations. Returning echoes are paired 1-to-1 with their delivered
/// listens as corroborating observations; any extra import beyond the
/// matching delivered listens, which only a repeated scrobble can make,
/// stands as a play of its own.
pub fn derive(inputs: &Inputs<'_>) -> Vec<Play> {
    let excluded = excluded(inputs.corrections);
    let overrides = RecordingOverrides::build(inputs.corrections);
    let (mut plays, mut override_ids) = derive_listens(inputs, &excluded, &overrides);
    derive_lines(inputs, &excluded, &overrides, &mut plays, &mut override_ids);
    derive_counters(inputs, &excluded, &overrides, &mut plays, &mut override_ids);
    let by_listen: HashMap<ObservationKey, usize> = plays
        .iter()
        .enumerate()
        .flat_map(|(at, play)| play.observations.iter().map(move |(obs, _)| (*obs, at)))
        .collect();
    let mut imports: Vec<&Import> = inputs.imports.iter().collect();
    imports.sort_by_key(|import| import.observation);
    let taken = derive_streams(inputs, &excluded, &overrides, &mut plays);
    let remaining: Vec<&Import> = imports
        .into_iter()
        .filter(|import| !taken.contains(&import.observation))
        .collect();
    let paired = pair_echoes(&remaining, &by_listen, &excluded);
    for import in remaining {
        let import_override = overrides.for_observation(
            import.observation,
            import.endpoint,
            import.source_item,
            import.played_at_ms,
        );
        if let Some(&at) = paired.get(&import.observation)
            && let Some(play) = plays.get_mut(at)
        {
            play.observations
                .push((import.observation, Role::Corroborating));
            play.joined.push((import.observation, Joined::Echo));
            play.excluded |= excluded.contains(&import.observation);
            if let Some((corr_id, chosen)) = import_override
                && override_ids
                    .get(at)
                    .copied()
                    .flatten()
                    .is_none_or(|prev| corr_id > prev)
            {
                play.recording = chosen.binding.map(|binding| binding.recording);
                play.appearance = chosen.binding.and_then(|binding| binding.appearance);
                if let Some(slot) = override_ids.get_mut(at) {
                    *slot = Some(corr_id);
                }
            }
            continue;
        }
        let binding = match import_override {
            Some((_, chosen)) => chosen.binding,
            None => inputs.bindings.get(&import.source_item).copied(),
        };
        plays.push(Play {
            observations: vec![(import.observation, Role::Primary)],
            listener: import.listener,
            recording: binding.map(|binding| binding.recording),
            appearance: binding.and_then(|binding| binding.appearance),
            source_item: import.source_item,
            time: source_time(
                import.listener,
                import.played_at_ms,
                TimeAnchor::Start,
                inputs.zone_periods,
            ),
            played_ms: None,
            track_duration_ms: None,
            outcome: Outcome::Listened,
            counts: true,
            count_basis: CountBasis::SourceVerdict,
            play_rule_version: inputs.rule.version,
            grouper_version: GROUPER_VERSION,
            excluded: excluded.contains(&import.observation),
            is_ours: false,
            context_kind: None,
            context_uuid: None,
            shuffle: None,
            joined: Vec::new(),
        });
    }
    plays
}

/// When a Spotify stream began: its end instant less the time played.
pub fn stream_start_ms(stream: &ritornel_contract::SpotifyStream) -> i64 {
    stream.ended_at_ms.saturating_sub(stream.played_ms)
}

/// The plays of Spotify's streams: one for each listen Spotify reported,
/// with the scrobbles the stream matcher joins to it, which the stream
/// speaks for. A joined play counts by the scrobble's verdict; a stream
/// alone is judged by its track's length. A listener's streams are offered
/// that listener's scrobbles alone. Returns the scrobbles joined.
fn derive_streams(
    inputs: &Inputs<'_>,
    excluded: &BTreeSet<ObservationKey>,
    overrides: &RecordingOverrides<'_>,
    plays: &mut Vec<Play>,
) -> BTreeSet<ObservationKey> {
    let listeners: BTreeSet<ListenerKey> = inputs
        .streams
        .iter()
        .map(|stream| stream.listener)
        .collect();
    let mut taken = BTreeSet::new();
    for listener in listeners {
        let streams: Vec<&StreamImport> = inputs
            .streams
            .iter()
            .filter(|stream| stream.listener == listener)
            .collect();
        // A scrobble set aside, or a listen of this library's own come
        // back, is offered to no stream.
        let mut offered: Vec<&Import> = inputs
            .imports
            .iter()
            .filter(|import| {
                import.listener == listener
                    && import.echo_of.is_empty()
                    && !excluded.contains(&import.observation)
            })
            .collect();
        offered.sort_by_key(|import| import.observation);
        taken.extend(derive_streams_of(
            &streams, &offered, inputs, excluded, overrides, plays,
        ));
    }
    taken
}

/// The plays of one listener's streams, `theirs`, with the scrobbles
/// offered to them.
fn derive_streams_of(
    theirs: &[&StreamImport],
    offered: &[&Import],
    inputs: &Inputs<'_>,
    excluded: &BTreeSet<ObservationKey>,
    overrides: &RecordingOverrides<'_>,
    plays: &mut Vec<Play>,
) -> BTreeSet<ObservationKey> {
    use crate::streams::{Scrobble, Stream, Tier, Tiers, judge_alone, match_streams, pins};
    let streams: Vec<Stream> = theirs
        .iter()
        .map(|stream| Stream {
            key: stream.key.clone(),
            record: stream.record.clone(),
        })
        .collect();
    let scrobbles: Vec<Scrobble> = offered
        .iter()
        .map(|import| Scrobble {
            observation: import.observation,
            key: import.key.clone(),
            at_ms: import.played_at_ms,
            artist: import.artist.clone(),
            title: import.title.clone(),
        })
        .collect();
    let pins = pins(
        inputs.corrections,
        theirs
            .iter()
            .zip(&streams)
            .map(|(stored, stream)| (stored.observation, stream)),
    );
    let matched = match_streams(&streams, &scrobbles, Tiers::ALL, &pins);
    let mut joins: HashMap<usize, Vec<(usize, Option<Tier>, bool)>> = HashMap::new();
    let mut taken = BTreeSet::new();
    for join in &matched.joins {
        joins
            .entry(join.event)
            .or_default()
            .push((join.scrobble, join.tier, join.second));
        if let Some(scrobble) = offered.get(join.scrobble) {
            taken.insert(scrobble.observation);
        }
    }
    for (index, event) in matched.events.iter().enumerate() {
        let members: Vec<&StreamImport> = event
            .streams
            .iter()
            .filter_map(|at| theirs.get(*at).copied())
            .collect();
        let Some(&head) = members.first() else {
            continue;
        };
        let mut observations = vec![(head.observation, Role::Primary)];
        let mut joined = Vec::new();
        for repeat in members.iter().skip(1) {
            observations.push((repeat.observation, Role::Corroborating));
            joined.push((repeat.observation, Joined::Repeat));
        }
        let mut own = false;
        let mut scrobbled: Vec<&Import> = Vec::new();
        for (scrobble, tier, second) in joins.get(&index).map(Vec::as_slice).unwrap_or_default() {
            let Some(&import) = offered.get(*scrobble) else {
                continue;
            };
            own |= !second;
            observations.push((import.observation, Role::Corroborating));
            joined.push((
                import.observation,
                match tier {
                    Some(Tier::Start) => Joined::Start,
                    Some(Tier::During) => Joined::During,
                    Some(Tier::Renamed) => Joined::Renamed,
                    None => Joined::Pin,
                },
            ));
            scrobbled.push(import);
        }
        let record = &head.record;
        let (counts, outcome, count_basis) = if own {
            // Its sender knew the track's length, which the export lacks.
            (true, Outcome::Listened, CountBasis::SourceVerdict)
        } else {
            let (counts, outcome) = judge_alone(
                record.played_ms,
                inputs.lengths.get(&record.track_uri).copied(),
                record.reason_end.as_deref(),
            );
            (counts, outcome, CountBasis::PlayRule)
        };
        let start = stream_start_ms(record);
        // Each record answers a correction's window by its own time, as
        // the store finds what a correction touches.
        let chosen = members
            .iter()
            .map(|stream| {
                (
                    stream.observation,
                    stream.endpoint,
                    stream.source_item,
                    start,
                )
            })
            .chain(scrobbled.iter().map(|import| {
                (
                    import.observation,
                    import.endpoint,
                    import.source_item,
                    import.played_at_ms,
                )
            }))
            .filter_map(|(observation, endpoint, item, at_ms)| {
                overrides.for_observation(observation, endpoint, item, at_ms)
            })
            .max_by_key(|(corr_id, _)| *corr_id);
        let binding = match chosen {
            Some((_, chosen)) => chosen.binding,
            None => inputs.bindings.get(&head.source_item).copied(),
        };
        plays.push(Play {
            excluded: observations
                .iter()
                .any(|(observation, _)| excluded.contains(observation)),
            observations,
            listener: head.listener,
            recording: binding.map(|binding| binding.recording),
            appearance: binding.and_then(|binding| binding.appearance),
            source_item: head.source_item,
            // Its end less the time played, marked as dated from its end,
            // since a pause would make the start it gives late.
            time: source_time(head.listener, start, TimeAnchor::End, inputs.zone_periods),
            played_ms: Some(record.played_ms),
            track_duration_ms: None,
            outcome,
            counts,
            count_basis,
            play_rule_version: inputs.rule.version,
            grouper_version: GROUPER_VERSION,
            is_ours: false,
            context_kind: None,
            context_uuid: None,
            shuffle: record.shuffle,
            joined,
        });
    }
    taken
}

/// The plays of the lines of play logs. Each is one play, but a line that
/// another log holds too: the same listener's play of the same recording, at
/// the same instant and the same position, joins the first. Lines that are
/// alike are joined one to one, each log's first to the first, and so on.
fn derive_lines(
    inputs: &Inputs<'_>,
    excluded: &BTreeSet<ObservationKey>,
    overrides: &RecordingOverrides<'_>,
    plays: &mut Vec<Play>,
    override_ids: &mut Vec<Option<ObservationKey>>,
) {
    /// What two lines are alike by, and which of a log's own that are.
    type Alike = (ListenerKey, RecordingKey, i64, Option<i64>, Option<i64>);
    let mut lines: Vec<&DeviceLine> = inputs.device_lines.iter().collect();
    lines.sort_by_key(|line| line.observation);
    let mut seen: HashMap<(Alike, EndpointKey), usize> = HashMap::new();
    let mut first: HashMap<(Alike, usize), usize> = HashMap::new();
    for line in lines {
        let time = line_time(line, inputs.zone_periods);
        let chosen = overrides.for_observation(
            line.observation,
            line.endpoint,
            line.source_item,
            time.event_at_ms,
        );
        let binding = match chosen {
            Some((_, chosen)) => chosen.binding,
            None => inputs.bindings.get(&line.source_item).copied(),
        };
        let recording = binding.map(|binding| binding.recording);
        let alike = recording
            .zip(time.event_at_ms)
            .filter(|_| !line.possible_repeat)
            .map(|(recording, at_ms)| {
                (
                    line.listener,
                    recording,
                    at_ms,
                    line.position_ms,
                    line.length_ms,
                )
            });
        if let Some(alike) = alike {
            let occurrence = seen.entry((alike, line.endpoint)).or_default();
            let nth = *occurrence;
            *occurrence += 1;
            match first.entry((alike, nth)) {
                std::collections::hash_map::Entry::Occupied(at) => {
                    if let Some(play) = plays.get_mut(*at.get()) {
                        play.observations
                            .push((line.observation, Role::Corroborating));
                        play.joined.push((line.observation, Joined::Repeat));
                        play.excluded |= excluded.contains(&line.observation);
                        continue;
                    }
                }
                std::collections::hash_map::Entry::Vacant(to) => {
                    to.insert(plays.len());
                }
            }
        }
        let (counts, outcome) = match (line.position_ms, line.length_ms) {
            _ if line.possible_repeat => (false, Outcome::Unknown),
            (Some(position), Some(length)) if inputs.rule.counts(position, length) => {
                (true, Outcome::Listened)
            }
            // A line does not say whether the listener moved on.
            (Some(_), Some(_)) => (false, Outcome::Partial),
            _ => (false, Outcome::Unknown),
        };
        plays.push(Play {
            observations: vec![(line.observation, Role::Primary)],
            listener: line.listener,
            recording,
            appearance: binding.and_then(|binding| binding.appearance),
            source_item: line.source_item,
            time,
            played_ms: None,
            track_duration_ms: line.length_ms,
            outcome,
            counts,
            count_basis: CountBasis::DevicePosition,
            play_rule_version: inputs.rule.version,
            grouper_version: GROUPER_VERSION,
            excluded: excluded.contains(&line.observation),
            is_ours: true,
            context_kind: None,
            context_uuid: None,
            shuffle: None,
            joined: Vec::new(),
        });
        override_ids.push(chosen.map(|(corr_id, _)| corr_id));
    }
}

/// The plays counted by a device's play counters: each is one undated play
/// bounded by `[not_before_ms, not_after_ms]`, counting by the device's own
/// verdict.
fn derive_counters(
    inputs: &Inputs<'_>,
    excluded: &BTreeSet<ObservationKey>,
    overrides: &RecordingOverrides<'_>,
    plays: &mut Vec<Play>,
    override_ids: &mut Vec<Option<ObservationKey>>,
) {
    let mut counters: Vec<&DeviceCounter> = inputs.device_counters.iter().collect();
    counters.sort_by_key(|counter| counter.observation);
    for counter in counters {
        let end = counter.not_after_ms.max(counter.not_before_ms);
        let chosen = overrides.for_observation(
            counter.observation,
            counter.endpoint,
            counter.source_item,
            ObservationWindowTime::Bounds(counter.not_before_ms, end),
        );
        let binding = match chosen {
            Some((_, chosen)) => chosen.binding,
            None => inputs.bindings.get(&counter.source_item).copied(),
        };
        plays.push(Play {
            observations: vec![(counter.observation, Role::Primary)],
            listener: counter.listener,
            recording: binding.map(|binding| binding.recording),
            appearance: binding.and_then(|binding| binding.appearance),
            source_item: counter.source_item,
            time: PlayTime {
                event_at_ms: None,
                anchor: TimeAnchor::None,
                clock_basis: ClockBasis::None,
                precision_ms: None,
                zone_name: None,
                zone_basis: ZoneBasis::None,
                local: None,
                calendar_basis: CalendarBasis::None,
                bounds_ms: Some((counter.not_before_ms, end)),
            },
            played_ms: None,
            track_duration_ms: None,
            outcome: Outcome::Listened,
            counts: true,
            count_basis: CountBasis::SourceVerdict,
            play_rule_version: inputs.rule.version,
            grouper_version: GROUPER_VERSION,
            excluded: excluded.contains(&counter.observation),
            is_ours: true,
            context_kind: None,
            context_uuid: None,
            shuffle: None,
            joined: Vec::new(),
        });
        override_ids.push(chosen.map(|(corr_id, _)| corr_id));
    }
}

/// The plays of the listens: one for each chain, paired with the newest
/// `set_recording` correction ID that applied to each play, if any.
fn derive_listens(
    inputs: &Inputs<'_>,
    excluded: &BTreeSet<ObservationKey>,
    overrides: &RecordingOverrides<'_>,
) -> (Vec<Play>, Vec<Option<ObservationKey>>) {
    let mut plays = Vec::new();
    let mut override_ids = Vec::new();
    for chain in chains(inputs.listens) {
        let listens: Vec<&Listen> = chain
            .iter()
            .filter_map(|index| inputs.listens.get(*index))
            .collect();
        let (Some(&head), Some(&last)) = (listens.first(), listens.last()) else {
            continue;
        };
        let played_ms = listens.iter().fold(0_i64, |total, listen| {
            total.saturating_add(listen.played_ms.max(0))
        });
        let (counts, outcome) = judge(
            &inputs.rule,
            played_ms,
            head.track_duration_ms,
            last.end_reason,
        );
        let chain_override = listens
            .iter()
            .filter_map(|listen| {
                overrides.for_observation(
                    listen.observation,
                    listen.endpoint,
                    listen.source_item,
                    listen.started_at_ms,
                )
            })
            .max_by_key(|(corr_id, _)| *corr_id);
        let binding = match chain_override {
            Some((_, chosen)) => chosen.binding,
            None => inputs.bindings.get(&head.source_item).copied(),
        };
        plays.push(Play {
            observations: listens
                .iter()
                .enumerate()
                .map(|(at, listen)| {
                    let role = if at == 0 {
                        Role::Primary
                    } else {
                        Role::Corroborating
                    };
                    (listen.observation, role)
                })
                .collect(),
            listener: head.listener,
            recording: binding.map(|binding| binding.recording),
            appearance: binding.and_then(|binding| binding.appearance),
            source_item: head.source_item,
            time: play_time(head, inputs.zone_periods),
            played_ms: Some(played_ms),
            track_duration_ms: Some(head.track_duration_ms),
            outcome,
            counts,
            count_basis: CountBasis::PlayRule,
            play_rule_version: inputs.rule.version,
            grouper_version: GROUPER_VERSION,
            excluded: listens
                .iter()
                .any(|listen| excluded.contains(&listen.observation)),
            is_ours: true,
            context_kind: Some(head.context_kind),
            context_uuid: head.context_uuid,
            shuffle: Some(head.shuffle),
            joined: listens
                .iter()
                .skip(1)
                .map(|listen| (listen.observation, Joined::Chain))
                .collect(),
        });
        override_ids.push(chain_override.map(|(corr_id, _)| corr_id));
    }
    (plays, override_ids)
}

/// How a play enters History totals and dated views, evaluated against `now_ms`.
///
/// Every counted, eligible, dated play counts (no daily-volume cutoff).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayDisposition {
    /// Does not count (`!counts || excluded`): excluded from totals, rankings,
    /// and period buckets, while still appearing marked in the play log.
    Uncounted,
    /// Counts in lifetime totals only: has no instant, no local date (no known
    /// time zone), or was stamped after `now_ms` (future-dated).
    Undated,
    /// Counts in lifetime totals and in period buckets, rankings, listening
    /// days, and first/last dates on `local_date` (`YYYYMMDD`), with
    /// `at_ms <= now_ms`.
    Dated {
        /// Play start instant in Unix milliseconds (`<= now_ms`).
        at_ms: i64,
        /// Play local calendar date as `YYYYMMDD`.
        local_date: i64,
    },
}

/// Classifies a play under Ritornel's single counted-play rule: every counted,
/// non-excluded play enters lifetime totals, and enters dated buckets,
/// rankings, listening days, and first/last dates if and only if it has both
/// an instant at or before `now_ms` and a local calendar date.
pub const fn classify_play(
    counts: bool,
    excluded: bool,
    at_ms: Option<i64>,
    local_date: Option<i64>,
    now_ms: i64,
) -> PlayDisposition {
    if !counts || excluded {
        return PlayDisposition::Uncounted;
    }
    match (at_ms, local_date) {
        (Some(at_ms), Some(local_date)) if at_ms <= now_ms => {
            PlayDisposition::Dated { at_ms, local_date }
        }
        _ => PlayDisposition::Undated,
    }
}

/// Gap between one play's end and the next play's start that begins a new
/// listening session: 30 minutes. Midnight never splits a session.
pub const SESSION_GAP_MS: i64 = 30 * 60 * 1_000;

/// Timing of one play for session grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPlay {
    /// Play start instant in Unix milliseconds (`None` if undated).
    pub started_at_ms: Option<i64>,
    /// Audio actually rendered, when known (captures and Spotify imports).
    pub played_ms: Option<i64>,
    /// Track duration, when known (play's `track_duration_ms` or bound
    /// track's `display_duration_ms`).
    pub duration_ms: Option<i64>,
}

impl SessionPlay {
    /// Estimated end instant: `started_at_ms + played_ms` when `played_ms` is
    /// present, falling back to `started_at_ms + duration_ms` when `duration_ms`
    /// is present, and `started_at_ms` when neither is known. Negative spans
    /// clamp to zero.
    pub fn ended_at_ms(self) -> Option<i64> {
        let start = self.started_at_ms?;
        let span = self
            .played_ms
            .or(self.duration_ms)
            .map_or(0, |ms| ms.max(0));
        Some(start.saturating_add(span))
    }
}

/// Whether `next` starts a new listening session after `previous` (in
/// chronological order, oldest first).
///
/// A session begins when there is no preceding play, when either play has no
/// start instant, or when `next.started_at_ms - previous.ended_at_ms >=
/// SESSION_GAP_MS`. Midnight never splits a session; overlapping plays
/// (negative gap) stay in the same session.
pub fn starts_session(previous: Option<SessionPlay>, next: SessionPlay) -> bool {
    let (Some(prev_end), Some(next_start)) = (
        previous.and_then(SessionPlay::ended_at_ms),
        next.started_at_ms,
    ) else {
        return true;
    };
    next_start.saturating_sub(prev_end) >= SESSION_GAP_MS
}

/// Local weekday and hour-of-day predicate evaluated in each play's own zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WhenFilter {
    /// Bitmask of allowed `local_dow` values (`1 << dow`, where `0` is Sunday);
    /// `0` allows every day of the week.
    pub weekday_mask: u8,
    /// Inclusive `(from_hour, to_hour)` in `0..=23`. When `from > to`, wraps
    /// past midnight (`hour >= from || hour <= to`).
    pub hours: Option<(u8, u8)>,
}

impl WhenFilter {
    /// Whether a play's local weekday (`0..=6`, Sunday = 0) and local hour
    /// (`0..=23`) satisfy this filter. Returns `false` if a required field is
    /// missing or out of range.
    pub fn matches(self, local_dow: Option<i64>, local_hour: Option<i64>) -> bool {
        if self.weekday_mask != 0 {
            let Some(dow) = local_dow
                .and_then(|d| u8::try_from(d).ok())
                .filter(|&d| d < 7)
            else {
                return false;
            };
            if (self.weekday_mask & (1_u8 << dow)) == 0 {
                return false;
            }
        }
        if let Some((from, to)) = self.hours {
            let Some(hour) = local_hour
                .and_then(|h| u8::try_from(h).ok())
                .filter(|&h| h < 24)
            else {
                return false;
            };
            let in_hours = if from <= to {
                (from..=to).contains(&hour)
            } else {
                hour >= from || hour <= to
            };
            if !in_hours {
                return false;
            }
        }
        true
    }
}

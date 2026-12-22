//! Reading history: recent listening, "on this day", and the rebuild of
//! the derived tables. See "Queries" and "Incremental updates and rebuilds"
//! in docs/internals/history.md.
//!
//! Direct history queries serve history reads without opening a list view
//! (see "Large lists" in docs/internals/contract.md).
//!
//! What a page says of your history with an artist or an album is one call
//! each, `history.artist` and `history.album`, answered with a
//! [`HistoryOf`]: the sentence in its banner and the plays by year for its
//! picture ("Album and artist pages" in docs/internals/desktop.md). What
//! Lean back says about the song that is playing is `history.recording`,
//! answered with a [`RecordingHistory`].
//!
//! Every artist and every album heard, with files or not, are listed by
//! `history.artists` and `history.albums`. One that has no files is named by
//! its key, which the two page calls also take ("History by artist and
//! album" in docs/internals/history.md).

use serde::{Deserialize, Serialize};

use crate::{AlbumRef, AlbumTile, DominantColor, Receipt};
use crate::{
    ArtistId, CommandId, ImageId, ObservationId, PlayId, RecordingId, ReleaseGroupId, TrackId,
};

open_enum! {
    /// What became of a play.
    pub enum PlayOutcome {
        /// It counts.
        Listened = "listened",
        /// It does not count, and the listener moved on.
        Skipped = "skipped",
        /// It does not count, and the listener did not move on.
        Partial = "partial",
        /// Nothing says.
        Unknown = "unknown",
    }
}

/// What a play was of: its track as the library shows it. For a play whose
/// file is bound to no track yet, the fields are those of the track that
/// was queued, and the IDs are left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct PlayedTrack {
    /// The appearance the play is bound to. Left out while the file that
    /// was heard is bound to no track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_id: Option<TrackId>,
    /// The recording the play is bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_id: Option<RecordingId>,
    /// The title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The artist credit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The album.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// Canonical History reference for this play's song, accepted verbatim as
    /// `scope.subject`. Left out when the play has no title, when an unbound
    /// play has an empty artist or title key (such plays stay in listening
    /// totals while not being song subjects), or by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song_subject: Option<HistorySubject>,
    /// Canonical History reference for this play's primary (first-credited)
    /// artist, accepted verbatim as `scope.subject`. Left out when unattributed
    /// or when an unbound artist key is empty, and by servers before contract
    /// 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_subject: Option<HistorySubject>,
    /// Canonical History reference for this play's album, accepted verbatim as
    /// `scope.subject`. Left out when no album is known or when an unbound
    /// album has an empty artist or title key, and by servers before contract
    /// 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_subject: Option<HistorySubject>,
    /// Picture for this play's record, when the hub has one. Says nothing about
    /// whether the music is in the library (told only by its subject). May
    /// differ between reads of the same subject (key caches on `imageId`, never
    /// on the subject), and a failed load must be treated as no picture. Left
    /// out when none is available or by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// Stored dominant colour of `imageId`, when already measured. Never
    /// decoded during a History read and says nothing about library membership;
    /// left out when absent, close to grey, not yet measured, or by servers
    /// before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dominant_color: Option<DominantColor>,
}

/// One capture behind a play: a listen this or another server recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct PlayedCapture {
    /// The capture.
    pub observation_id: ObservationId,
    /// When it began, by the playing server's clock.
    pub started_at_ms: i64,
    /// When it ended, by the same clock.
    pub ended_at_ms: i64,
    /// Why it began: `user_pick`, `auto_advance`, `repeat` or `resume`.
    pub start_reason: String,
    /// Why it ended: `finished`, `next`, `previous`, `jump`, `replaced`,
    /// `removed`, `stopped`, `error`, `output_lost`, `shutdown` or `crash`.
    pub end_reason: String,
    /// Where in the track it began.
    pub start_position_ms: u64,
    /// Where it ended.
    pub end_position_ms: u64,
    /// Audio actually rendered.
    pub played_ms: u64,
    /// The capture it continues after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues_observation_id: Option<ObservationId>,
    /// The zone the playing server was in at its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone_name: Option<String>,
}

/// One play.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Play {
    /// The play. Its ID is computed, and a client that meets one it does
    /// not know reads again.
    pub play_id: PlayId,
    /// When it was: when it began for a listen, or worked out from its end
    /// for a stream or a player's log. Left out for a play with no date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub played_at_ms: Option<i64>,
    /// Its local date, as `YYYY-MM-DD`, in `zoneName`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
    /// Its local hour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_hour: Option<u32>,
    /// The zone its local date is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone_name: Option<String>,
    /// That zone's offset from UTC then, in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset_minutes: Option<i32>,
    /// Which clock its time rests on: `hub_age` or `server_wall` for a
    /// listen, `source_utc` for a play another service reported, `device_wall`
    /// or `device_offset` for a player's log, or `none` for an undated play.
    pub clock_basis: String,
    /// What it was of.
    pub track: PlayedTrack,
    /// Audio rendered, over every listen of it. Left out where played time is
    /// not known, such as a scrobble or a player's log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub played_ms: Option<u64>,
    /// The track's length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// What became of it.
    pub outcome: PlayOutcome,
    /// Whether it counts, by the play rule.
    pub counts: bool,
    /// Whether it is excluded.
    pub excluded: bool,
    /// The captures behind it, the first first.
    pub captures: Vec<PlayedCapture>,
}

/// Where a page of `history.recent` ended: its last play's instant and
/// ID. The next page is asked for with it, and begins with the play after
/// that one, even one of the same instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PlayCursor {
    /// The play's instant. Left out for a play with no date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub played_at_ms: Option<i64>,
    /// The play's ID.
    pub play_id: PlayId,
}

/// The params of `history.recent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryRecentParams {
    /// How many plays, at most 500. The default is 20; pre-contract-20
    /// behaviour clamps `0` to `1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Only plays after this one, newest first: the `next` of the page
    /// before.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_cursor_opt"
    )]
    pub before: Option<PlayCursor>,
}

/// `history.recent` reads its cursor strictly; a page's `next` is read as
/// [`PlayCursor`] reads itself.
fn strict_play_cursor_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<PlayCursor>, D::Error> {
    crate::list::strict_opt_with(d, |val| {
        crate::list::check_fields(val, &["playedAtMs", "playId"])
    })
}

/// The result of `history.recent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RecentPlays {
    /// The plays, newest first.
    pub plays: Vec<Play>,
    /// Where the next page begins, when this one was full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub next: Option<PlayCursor>,
    /// Listens this server has finished and not yet delivered to history.
    pub undelivered: u64,
}

/// The params of `history.onThisDay`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OnThisDayParams {
    /// The day, as `MM-DD`. The default is today, where the server is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub day: Option<String>,
}

/// The result of `history.onThisDay`: the plays that count on that day of
/// any year, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OnThisDay {
    /// The day, as `MM-DD`.
    pub day: String,
    /// The plays.
    pub plays: Vec<Play>,
}

/// The params of `history.export`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryExportParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The folder, on the server's own disk, an absolute path, that the
    /// export's own folder is made in. It must be there.
    pub folder: String,
}

/// The result of `history.export`: where the record was written, and how
/// much of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HistoryExported {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: crate::Receipt,
    /// The export's folder, on the server's own disk.
    pub path: String,
    /// The format's version, in its `manifest.json` too.
    pub version: u32,
    /// How many observations: listens, import records and corrections.
    pub observations: u64,
    /// How many ratings and loves, each one said or cleared.
    pub ratings: u64,
    /// How many plays sent, or to be sent, to a service such as Last.fm.
    #[serde(default)]
    pub deliveries: u64,
    /// How many plays in the table derived from them.
    pub plays: u64,
}

/// The params of `history.rebuild`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryRebuildParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// Say what would change, and change nothing.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub dry_run: bool,
}

/// The result of `history.rebuild`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HistoryRebuilt {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// Whether nothing was changed.
    pub dry_run: bool,
    /// Plays before.
    pub before: u64,
    /// Plays after.
    pub after: u64,
    /// Plays that are new, gone or different.
    pub changed: u64,
}

/// A run of words in a sentence, set apart where it is `strong`: the facts
/// a sentence turns on, a month or a count, are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Phrase {
    /// The words.
    pub text: String,
    /// Whether they are set apart.
    pub strong: bool,
}

/// How many plays fell in one year, by their local dates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct YearPlays {
    /// The year.
    pub year: i32,
    /// The plays.
    pub plays: u64,
}

/// The years a listener's history runs over: from the year of their first
/// dated play to this one. Every picture of years is drawn across it, so
/// that a year stands in the same place on every page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct YearSpan {
    /// The first year.
    pub from_year: i32,
    /// This year.
    pub to_year: i32,
}

/// One of the records of an artist that was played most.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RecordPlayed {
    /// The record, as an Albums tile shows it.
    #[serde(flatten)]
    pub tile: AlbumTile,
    /// Its plays, dated or not.
    pub plays: u64,
    /// The year it was played most: the first such, when two tie. Left out
    /// when none of its plays has a date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub peak_year: Option<i32>,
}

/// The result of `history.artist` and `history.album`: what a page says of
/// the listener's history with an artist or an album.
///
/// It counts the plays that count and are not excluded. Of the library's
/// artist or album, they are of songs the library has bound them to: an
/// artist's are the plays of their songs, by the credit of the appearance
/// each was heard from or else its recording's; an album's are those heard
/// from one of its versions. Of a name heard that is none of the
/// library's, they are the plays heard under it ("Queries" in
/// docs/internals/history.md). It is read again whenever plays change: a
/// binding made later moves them here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryOf {
    /// The plays, dated or not.
    pub plays: u64,
    /// The local date of the first play, as `YYYY-MM-DD`. Left out when the
    /// first play has no local date, though a later one has. A play whose
    /// instant is after now, by a clock that was wrong, is neither the
    /// first nor the last, so both are left out when every play is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_played_date: Option<String>,
    /// The local date of the last play, as `YYYY-MM-DD`. Left out when the
    /// last play has no local date, though an earlier one has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_date: Option<String>,
    /// The plays in the 365 days before now.
    pub last_year: u64,
    /// The dated plays by year, oldest first. A year with none is left out,
    /// and so is a play whose instant is after now.
    pub years: Vec<YearPlays>,
    /// The years the listener's whole history runs over. Left out while
    /// there is no dated play at all, of anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<YearSpan>,
    /// For an artist, the records played most, most first, at most six. For
    /// an album, none.
    pub records: Vec<RecordPlayed>,
    /// The one sentence a page says of it, in its banner. Empty when there
    /// is nothing true to say, which is when there are no plays.
    pub sentence: Vec<Phrase>,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// The params of `history.artist`: the library's artist, by its ID, or
/// an artist heard, by their name's key as `history.artists` gives it. A
/// key that names exactly one of the library's artists a name can be (one
/// with a record, one a bound song's credit names, or one credited on a
/// record heard from) answers with that artist, so a key kept from before
/// their record was bought still arrives.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryArtistParams {
    /// The library's artist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<ArtistId>,
    /// An artist heard, by their name's key.
    /// The key is opaque and not to be stored long-term: store `artistId` when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// The params of `history.album`: the library's album, by its record or
/// one release, or an album heard, by its artist's key and its own, as
/// `history.albums` gives them. Keys that name exactly one of the library's
/// records answer with that record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryAlbumParams {
    /// The library's album.
    #[serde(
        rename = "ref",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::list::strict_album_ref_opt"
    )]
    pub album: Option<AlbumRef>,
    /// An album heard: its artist's key.
    /// The key is opaque and not to be stored long-term: store `ref` when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_key: Option<String>,
    /// An album heard: its own key, under its artist.
    /// The key is opaque and not to be stored long-term: store `ref` when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// How `history.artists`, `history.albums`, and `history.songs` order what
/// they list. Ties break in one canonical order everywhere (ranked lists,
/// `history.span` top items, and `history.search`): normalised name or title
/// key ascending, then normalised artist key ascending (for albums and songs),
/// then canonical tie ID ascending (`artist.id`/`release_group.id`/`recording.id`
/// for library entities, `-heard_artist.id`/`-heard_album.id`/`-1` for unbound
/// entities).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HeardOrder {
    /// Played most first.
    #[default]
    Plays,
    /// First heard longest ago first.
    First,
    /// Last heard most recently first.
    Last,
    /// Most distinct local listening days first.
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 20)))]
    Days,
}

/// Day of the week in a play's local calendar, for filtering History reads.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    /// Sunday (`local_dow = 0`).
    Sunday = 0,
    /// Monday (`local_dow = 1`).
    Monday = 1,
    /// Tuesday (`local_dow = 2`).
    Tuesday = 2,
    /// Wednesday (`local_dow = 3`).
    Wednesday = 3,
    /// Thursday (`local_dow = 4`).
    Thursday = 4,
    /// Friday (`local_dow = 5`).
    Friday = 5,
    /// Saturday (`local_dow = 6`).
    Saturday = 6,
}

impl Weekday {
    /// The SQLite `local_dow` integer (`0` for Sunday through `6` for Saturday).
    pub const fn to_dow(self) -> u8 {
        self as u8
    }
}

/// Local weekday and hour-of-day filter evaluated in each play's own zone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct TimeOfWeek {
    /// Local weekdays to include. Omit for every day of the week; must not be
    /// empty when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekdays: Option<Vec<Weekday>>,
    /// First local hour (`0..=23`, inclusive). Must be paired with `toHour`;
    /// omit both for every hour of the day. When `fromHour > toHour`, wraps
    /// past midnight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hour: Option<u8>,
    /// Last local hour (`0..=23`, inclusive). Must be paired with `fromHour`;
    /// omit both for every hour of the day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_hour: Option<u8>,
}

/// Shared time and music scope for History reads (`history.artists`,
/// `history.albums`, `history.songs`, `history.neighbors`, `history.search`,
/// `history.span`, `history.plays`, and `history.sessions`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryScope {
    /// First local date to include, as `YYYY-MM-DD` (inclusive). Omit for no
    /// lower date bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_date: Option<String>,
    /// Last local date to include, as `YYYY-MM-DD` (inclusive). Omit for no
    /// upper date bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_date: Option<String>,
    /// Narrow by local weekday and/or hour of day. Omit to include all weekdays
    /// and hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_of_week: Option<TimeOfWeek>,
    /// Narrow to one artist, album, or song. Omit for all music.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_history_subject_opt"
    )]
    pub subject: Option<HistorySubject>,
}

impl HistoryScope {
    /// Whether no date bound, time-of-week filter, or subject is set.
    pub fn is_empty(&self) -> bool {
        self.from_date.is_none()
            && self.to_date.is_none()
            && self.time_of_week.is_none()
            && self.subject.is_none()
    }
}

/// Minimum calendar-year gap between the last play before the scope and the
/// first play in the scope's date range for [`HeardFilter::CameBack`].
pub const CAME_BACK_GAP_YEARS: u32 = 1;

/// Minimum all-time counted plays required for [`HeardFilter::OnlyThen`].
pub const ONLY_THEN_MIN_PLAYS: u64 = 3;

/// Minimum calendar years elapsed since the latest play before the server's
/// local today for [`HeardFilter::GoneQuiet`].
pub const GONE_QUIET_YEARS: u32 = 5;

/// Maximum `limit` allowed when `seriesBy` is requested on a ranked list.
pub const MAX_SERIES_LIMIT: u32 = 100;

/// Maximum inclusive calendar days allowed when `seriesBy: "day"` is requested
/// on a ranked list.
pub const MAX_SERIES_DAYS: u32 = 366;

/// Lifetime-aware filter for `history.artists`, `history.albums`, and
/// `history.songs`. Evaluated against each entity's own plays (ignoring
/// `scope.subject` and `scope.timeOfWeek`), leaving an entity out only when a
/// future-stamped play or an unknown-date interval could change the answer.
/// With `scope.subject`, each returned row's `firstPlayedDate` and
/// `lastPlayedDate` are narrowed to the subject while the filter still measures
/// the entity's own plays, so a client must not try to re-derive the filter
/// from the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HeardFilter {
    /// First ever played inside the scope's date range (`fromDate` required;
    /// every unknown-date interval starts on or after `fromDate`; no
    /// future-stamped plays).
    New,
    /// Played in scope after at least [`CAME_BACK_GAP_YEARS`] (1) calendar year
    /// away (`fromDate` required; `scope.timeOfWeek` refused as `invalid`;
    /// `scope.subject` allowed, with the filter measuring the entity's own
    /// plays while the row's `firstPlayedDate` is narrowed to the subject so
    /// clients must not re-derive `came_back` from the row; no unknown-date
    /// interval falls in the gap or can move either end across the one-year
    /// line; no future-stamped plays).
    CameBack,
    /// Every counted play ever falls inside the scope's date range, with at
    /// least [`ONLY_THEN_MIN_PLAYS`] (3) plays (`fromDate` or `toDate`
    /// required; every unknown-date interval lies inside the dates; no
    /// future-stamped plays).
    OnlyThen,
    /// Not played for at least [`GONE_QUIET_YEARS`] (5) calendar years before
    /// the server's local today (allowed with any scope; every unknown-date
    /// interval ends at least five calendar years before today; no
    /// future-stamped plays).
    GoneQuiet,
}

/// One non-empty calendar or hour bucket in a ranked list row's per-row
/// `series`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PeriodPlays {
    /// Bucket label matching [`SpanBucket::period`]: `YYYY` (`year`),
    /// `YYYY-MM` (`month`), `YYYY-MM-DD` (`day`), `YYYY-MM-DDTHH`
    /// (`day_hour`), or `00`..`23` (`hour`).
    pub period: String,
    /// Counted, dated plays of this row in scope falling in this bucket.
    pub plays: u64,
}

/// The params of `history.artists`, `history.albums`, and `history.songs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HeardListParams {
    /// The order. Played most first when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<HeardOrder>,
    /// How many to give. [`DEFAULT_HEARD`] (100) when left out. For
    /// pre-contract-20 `history.artists` and `history.albums`, at most
    /// [`MAX_HEARD`] (1,000, clamped) and `0` is accepted returning an empty
    /// page with `total`. For `history.songs` (contract 20), 1 to
    /// [`MAX_SONGS`] (500); `0` and values above [`MAX_SONGS`] are refused as
    /// `invalid`. When `seriesBy` is set on any list, values above
    /// [`MAX_SERIES_LIMIT`] (100) are refused as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// How many to pass over first. None when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
    /// Shared time and music scope (dates, time-of-week, and optional artist,
    /// album, or song). Omit for all music across all time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 20)))]
    pub scope: Option<HistoryScope>,
    /// Optional lifetime-aware filter (`new`, `came_back`, `only_then`, or
    /// `gone_quiet`). Omit for no lifetime filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 20)))]
    pub filter: Option<HeardFilter>,
    /// Optional per-row sparkline bucket granularity (`year`, `month`, `day`,
    /// `day_hour`, or `hour`). Omit to omit `Heard.series`. Requires
    /// `limit <= MAX_SERIES_LIMIT` (100); `day` requires `scope.fromDate` and
    /// `scope.toDate` spanning at most [`MAX_SERIES_DAYS`] (366) calendar days;
    /// `day_hour` requires `scope.fromDate` and `scope.toDate` spanning at most
    /// [`MAX_SPAN_DAY_HOUR_DAYS`] (64) calendar days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 20)))]
    pub series_by: Option<SpanGranularity>,
}

/// How many artists or albums a History list gives when not told.
pub const DEFAULT_HEARD: u32 = 100;

/// The most `history.artists` or `history.albums` gives in one call.
pub const MAX_HEARD: u32 = 1000;

/// The most `history.songs` or `history.neighbors` gives in one call (matching
/// [`MAX_PLAYS`]; values above this are refused as `invalid`).
pub const MAX_SONGS: u32 = 500;

/// Maximum number of [`SongAlbum`] entries returned per [`HeardSong`] (across
/// `history.songs` and `history.search`). When a song was heard from more
/// albums in scope, the top ten by plays (ties broken by the shared album tie
/// order) are kept and `albumCount` carries the total.
pub const MAX_SONG_ALBUMS: u32 = 10;

/// When an artist or an album was first and last heard, and how often:
/// the plays that count and are not excluded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Heard {
    /// The plays.
    pub plays: u64,
    /// The local date of the first play in scope, as `YYYY-MM-DD`, when one has
    /// a date. When `scope.subject` is set, this date is narrowed to the
    /// subject (while lifetime filters such as `came_back` evaluate the
    /// entity's own plays across all time, so clients must not re-derive
    /// filters from this field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_played_date: Option<String>,
    /// The local date of the last, as `YYYY-MM-DD`, when one has a date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_date: Option<String>,
    /// Distinct local listening dates (`YYYY-MM-DD`) on which this item was
    /// played within the queried period (dated plays only). Left out by
    /// servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<u64>,
    /// Total counted, non-excluded plays of this entity across all time (dated
    /// and undated alike, independent of `scope`). Left out by servers before
    /// contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime_plays: Option<u64>,
    /// Earliest local date (`YYYY-MM-DD`) among all counted, dated plays of
    /// this entity across all time. Left out when the entity has no dated plays
    /// or by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime_first_played_date: Option<String>,
    /// Latest local date (`YYYY-MM-DD`) among all counted, dated plays of this
    /// entity across all time. Left out when the entity has no dated plays or
    /// by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime_last_played_date: Option<String>,
    /// Latest local date (`YYYY-MM-DD`) among all counted, dated plays of this
    /// entity strictly before `scope.fromDate` (ignoring `scope.subject` and
    /// `scope.timeOfWeek`; when `scope.subject` is set, the row's `firstPlayedDate`
    /// is narrowed to the subject while `came_back` measures the entity's own
    /// plays, so clients must not re-derive the filter from these two dates).
    /// Present only when `scope.fromDate` is set and an earlier dated play
    /// exists; left out otherwise and by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_before_scope: Option<String>,
    /// Per-bucket play counts of this entity within the queried scope, in
    /// ascending bucket order, when `seriesBy` was requested. Left out when
    /// `seriesBy` was not requested or by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<Vec<PeriodPlays>>,
}

/// One artist heard, with files or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HeardArtist {
    /// Their name's key, which `history.artist` takes.
    /// The key is opaque and not to be stored long-term: store `artistId` when there is one.
    pub key: String,
    /// Their name: the library's, or as their plays spell it most.
    pub name: String,
    /// The library's artist, when they are one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_id: Option<ArtistId>,
    /// Canonical History reference, accepted verbatim as `scope.subject`.
    /// Left out by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub subject: Option<HistorySubject>,
    /// The artist's portrait, or else a record cover standing in for one. Says
    /// only that the hub has a picture for this row and nothing about whether
    /// the artist is in the library (told only by `subject`). May differ
    /// between reads of the same subject (key caches on `imageId`, never on the
    /// subject), and a failed load must be treated as no picture. Left out when
    /// none is available or by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// Whether `imageId` is an artist portrait rather than a record cover
    /// standing in for one. Says nothing about library membership. Present
    /// whenever `imageId` is set; left out otherwise and by servers before
    /// contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub portrait: Option<bool>,
    /// Stored dominant colour of `imageId`, when already measured. Never
    /// decoded during a History read and says nothing about library membership;
    /// left out when absent, close to grey, not yet measured, or by servers
    /// before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// How often and when.
    #[serde(flatten)]
    pub heard: Heard,
}

/// The result of `history.artists`: every artist heard, as asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HeardArtists {
    /// This page of them.
    pub artists: Vec<HeardArtist>,
    /// How many there are in all.
    pub total: u64,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// One album heard, with files or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HeardAlbum {
    /// Its artist's key, which `history.album` takes.
    /// The key is opaque and not to be stored long-term: store `releaseGroupId` when there is one.
    pub artist_key: String,
    /// Its own key, under its artist, which `history.album` takes.
    /// The key is opaque and not to be stored long-term: store `releaseGroupId` when there is one.
    pub key: String,
    /// Its artist's name and its own.
    pub artist_name: String,
    pub name: String,
    /// The library's release group, when it is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub release_group_id: Option<ReleaseGroupId>,
    /// Canonical History reference for this album, accepted verbatim as
    /// `scope.subject`. Left out by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub subject: Option<HistorySubject>,
    /// Canonical History reference for this album's credited artist, accepted
    /// verbatim as `scope.subject`. Omitted when the album is a compilation or
    /// its credited artist has no counted plays on it, and by servers before
    /// contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// Cover art for this album, when the hub has one. Says nothing about
    /// whether the album is in the library (told only by `subject`). May differ
    /// between reads of the same subject (key caches on `imageId`, never on the
    /// subject), and a failed load must be treated as no picture. Left out when
    /// none is available or by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// Stored dominant colour of `imageId`, when already measured. Never
    /// decoded during a History read and says nothing about library membership;
    /// left out when absent, close to grey, not yet measured, or by servers
    /// before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// How often and when.
    #[serde(flatten)]
    pub heard: Heard,
}

/// The result of `history.albums`: every album heard, as asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HeardAlbums {
    /// This page of them.
    pub albums: Vec<HeardAlbum>,
    /// How many there are in all.
    pub total: u64,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// The params of `history.recording`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordingHistoryParams {
    /// The track: the appearance that is playing, which names its song and
    /// its record.
    pub track_id: TrackId,
}

open_enum! {
    /// What a fact Lean back shows is about, so that a client can tell them
    /// apart.
    pub enum FactKind {
        /// How many times the recording was played, wherever it was heard, and
        /// when last.
        RecordingPlays = "recording_plays",
        /// When the record was first heard.
        FirstHeard = "first_heard",
        /// The year that held most of the record's plays.
        ItsYear = "its_year",
        /// The time of day the record is mostly played at.
        TimeOfDay = "time_of_day",
        /// The record was played on this day in an earlier year.
        OnThisDay = "on_this_day",
        /// The record's song that is played most.
        PlayedMost = "played_most",
        /// The record had not been played for over a year before today.
        NotSince = "not_since",
    }
}

/// One thing worth saying about what is playing, as Lean back sets it: a
/// line in large type and a smaller one under it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Fact {
    /// What it is about.
    pub kind: FactKind,
    /// The line in large type, with what it turns on set apart.
    pub head: Vec<Phrase>,
    /// The line under it. Left out when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub more: Option<String>,
}

/// The result of `history.recording`: what Lean back says about the song that
/// is playing and its record, one fact at a time ("History tab and Lean
/// back" in docs/internals/desktop.md).
///
/// It counts as a page does: the plays that count and are not excluded, of
/// songs the library has bound them to. The song's are the plays of its
/// recording, wherever it was heard; the record's are those heard from one
/// of its versions. A song with no such plays has no facts, and a client
/// shows its title and artist alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RecordingHistory {
    /// The facts, in the order they are shown.
    pub facts: Vec<Fact>,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// One layer of the picture of a listener's history: the artists first
/// heard in one year, and how much they were played in each month after.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct StreamLayer {
    /// The year its artists were first heard.
    pub year: i32,
    /// Their plays in each month of the history, the first first.
    pub plays: Vec<u64>,
    /// In each month, the artists of it played most, at most three, most
    /// first, by their place in [`HistoryStream::artists`].
    pub most: Vec<Vec<u32>>,
}

/// Legacy result of `history.stream`: the listener's whole history as a dense
/// monthly river in layers by the year each artist was first heard, together
/// with the leading artists per cohort (`StreamLayer.most`,
/// `HistoryStream.artists`).
///
/// Kept with its pre-contract-20 wire shape for older clients. In contract 20,
/// `history.span` (`by: "month"`, `layers: "artist_first_played_year"`) covers
/// the river's months, cohort years, play amounts per month and cohort, and
/// calendar range via `todayDate`; it does not carry the leading artists per
/// cohort (`StreamLayer.most`, `HistoryStream.artists`), which only
/// `history.stream` has.
///
/// Each month shown includes all counted, non-excluded plays with an eligible
/// local date in that month (instant at or before now). The chart runs through
/// the later of the server's current month and the latest month holding an
/// eligible play (for example, when a listener in an east-of-UTC zone has plays
/// in the next calendar month while the server's clock is still in the previous
/// month). Artists are resolved through `heard_artist` links, and each play
/// contributes once to its first-credited artist's first-heard layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HistoryStream {
    /// The first month, as `YYYY-MM`. Left out while there is no history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub from_month: Option<String>,
    /// Number of months shown, starting at `fromMonth`.
    pub months: u32,
    /// All the plays in each month.
    pub total: Vec<u64>,
    /// The layers, the oldest year first.
    pub layers: Vec<StreamLayer>,
    /// The artists the layers name.
    pub artists: Vec<String>,
    /// Always zero because no day is omitted for its play count.
    /// Retained for clients that require this field.
    pub days_left_out: u64,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// Canonical reference to an artist, album, or song in History.
///
/// Returned by History reads and accepted verbatim as `scope.subject`. When
/// emitted by the server, only the authoritative identifier is set (library
/// ID or `ref` when linked to the library; opaque heard key(s) only when
/// unbound), never both. Unbound songs with an empty artist or title key (and
/// unbound artists or albums with an empty key) cannot be addressed and are
/// never emitted as subjects anywhere, though their plays remain in listening
/// totals.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum HistorySubject {
    /// One artist, by library `artistId` or heard `key` (never both).
    Artist {
        /// The library's artist. Omitted for unbound artists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        artist_id: Option<ArtistId>,
        /// An artist heard, by their name's key. Omitted for library artists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        key: Option<String>,
    },
    /// One album, by library `ref` or by `(artistKey, key)` (never both).
    Album {
        /// The library's album. Omitted for unbound albums.
        #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        album: Option<AlbumRef>,
        /// An album heard: its artist's key. Omitted for library albums.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        artist_key: Option<String>,
        /// An album heard: its own key, under its artist. Omitted for library
        /// albums.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        key: Option<String>,
    },
    /// One song, by library `recordingId` or by `(artistKey, titleKey)` (never both).
    Song {
        /// The library's recording. Omitted for unbound songs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        recording_id: Option<RecordingId>,
        /// An unbound song heard: its artist's key. Omitted for library songs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        artist_key: Option<String>,
        /// An unbound song heard: its normalized title key. Omitted for library
        /// songs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        title_key: Option<String>,
    },
}

impl HistorySubject {
    /// Canonical reference to a library artist.
    pub fn artist_id(artist_id: ArtistId) -> Self {
        Self::Artist {
            artist_id: Some(artist_id),
            key: None,
        }
    }

    /// Canonical reference to an unbound heard artist.
    pub fn artist_key(key: String) -> Self {
        Self::Artist {
            artist_id: None,
            key: Some(key),
        }
    }

    /// Canonical reference to a library release group.
    pub fn album_group(id: ReleaseGroupId) -> Self {
        Self::Album {
            album: Some(AlbumRef::ReleaseGroup { id }),
            artist_key: None,
            key: None,
        }
    }

    /// Canonical reference to an unbound heard album.
    pub fn album_keys(artist_key: String, key: String) -> Self {
        Self::Album {
            album: None,
            artist_key: Some(artist_key),
            key: Some(key),
        }
    }

    /// Canonical reference to a bound recording.
    pub fn song_recording(recording_id: RecordingId) -> Self {
        Self::Song {
            recording_id: Some(recording_id),
            artist_key: None,
            title_key: None,
        }
    }

    /// Canonical reference to an unbound heard song.
    pub fn song_keys(artist_key: String, title_key: String) -> Self {
        Self::Song {
            recording_id: None,
            artist_key: Some(artist_key),
            title_key: Some(title_key),
        }
    }
}

fn check_strict_history_subject<E: serde::de::Error>(val: &serde_json::Value) -> Result<(), E> {
    crate::list::check_tagged(
        val,
        "type",
        &[
            ("artist", &["type", "artistId", "key"]),
            ("album", &["type", "ref", "artistKey", "key"]),
            ("song", &["type", "recordingId", "artistKey", "titleKey"]),
        ],
    )?;
    if let Some(album) = val.get("ref").filter(|v| !v.is_null()) {
        crate::list::check_tagged(
            album,
            "type",
            &[
                ("release_group", &["type", "id"]),
                ("release", &["type", "id"]),
            ],
        )?;
    }
    Ok(())
}

fn strict_history_subject_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<HistorySubject>, D::Error> {
    crate::list::strict_opt_with(d, check_strict_history_subject)
}

/// Bucket granularity for `history.span`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SpanGranularity {
    /// One bucket per calendar year (`YYYY`).
    Year,
    /// One bucket per calendar month (`YYYY-MM`).
    Month,
    /// One bucket per calendar day (`YYYY-MM-DD`). Requires `scope.fromDate`
    /// and `scope.toDate` spanning at most [`MAX_SPAN_DAYS`] (366) inclusive
    /// calendar days (refused as `invalid` otherwise).
    Day,
    /// One bucket per local calendar day and wall-clock hour
    /// (`YYYY-MM-DDTHH`, `00`..`23` in each play's own zone). Requires
    /// `scope.fromDate` and `scope.toDate` spanning at most
    /// [`MAX_SPAN_DAY_HOUR_DAYS`] (64) inclusive calendar days.
    DayHour,
    /// One bucket per local hour of day (`00`..`23`) summed across the scope,
    /// evaluated in each play's own zone.
    Hour,
}

/// Default number of top subjects returned per bucket when `top` is set on
/// `history.span`.
pub const DEFAULT_SPAN_TOP: u32 = 3;
/// Maximum number of top subjects returned per bucket on `history.span`.
pub const MAX_SPAN_TOP: u32 = 5;
/// Maximum number of buckets allowed when `top` is requested on
/// `history.span`.
pub const MAX_SPAN_TOP_BUCKETS: u32 = 64;
/// Maximum number of inclusive calendar days allowed when `by` is `day` on
/// `history.span` (matching [`MAX_SERIES_DAYS`]).
pub const MAX_SPAN_DAYS: u32 = 366;
/// Maximum number of inclusive calendar days allowed when `by` (or `seriesBy`)
/// is `day_hour` (`YYYY-MM-DDTHH`, at most 64 × 24 = 1,536 sparse cells).
pub const MAX_SPAN_DAY_HOUR_DAYS: u32 = 64;

/// Which kind of subject fills each bucket's `top` list on `history.span`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SpanTopKind {
    /// Top artists in each bucket.
    Artists,
    /// Top albums in each bucket.
    Albums,
    /// Top songs in each bucket.
    Songs,
}

/// Per-bucket top-subjects request on `history.span`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct SpanTopParams {
    /// Which kind of subject fills each bucket's `top` list (`artists`,
    /// `albums`, or `songs`). Requesting the same kind as `scope.subject` is
    /// defined (for example, `kind: "artists"` under an artist subject returns
    /// that artist plus co-credited artists).
    pub kind: SpanTopKind,
    /// How many top subjects to return per bucket (1 to [`MAX_SPAN_TOP`] (5),
    /// default [`DEFAULT_SPAN_TOP`] (3) when omitted; `0` and values above
    /// [`MAX_SPAN_TOP`] are refused as `invalid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Optional stacked layer breakdown for `history.span`. Omitting `layers`
/// returns totals only (`series` and each bucket's `layers` are empty) for
/// every selection. Any combination of `layers` and `scope.subject` other than
/// the one listed on each variant is refused as `invalid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SpanLayers {
    /// Split each bucket by the calendar year each play's primary
    /// (first-credited) artist was first played across all time. Valid only
    /// when `scope.subject` is omitted (all music); refused as `invalid` with
    /// any subject. On a play credited to several artists, the first-credited
    /// artist's cohort receives the play once so layers sum to `plays` (while
    /// every credited artist updates its own earliest-played year).
    ArtistFirstPlayedYear,
    /// Split each bucket by album (uncapped; plays with no album stay in
    /// `plays` without a layer). Valid only when `scope.subject` is an artist;
    /// refused as `invalid` otherwise.
    Albums,
    /// Split each bucket by song (uncapped; unbound plays with an empty artist
    /// or title key stay in `plays` without a layer). Valid only when
    /// `scope.subject` is an album; refused as `invalid` otherwise.
    Songs,
}

/// The params of `history.span`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySpanParams {
    /// Shared time and music scope (dates, time-of-week, and optional artist,
    /// album, or song). Omit for all music across all time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<HistoryScope>,
    /// Bucket granularity: `year`, `month`, `day`, `day_hour`, or `hour`.
    /// Request-only date guards (refused as `invalid` otherwise): `day`
    /// requires both `scope.fromDate` and `scope.toDate` spanning at most
    /// [`MAX_SPAN_DAYS`] (366) inclusive calendar days; `day_hour` requires
    /// both spanning at most [`MAX_SPAN_DAY_HOUR_DAYS`] (64) inclusive
    /// calendar days; `year`, `month`, and `hour` require no date bounds.
    pub by: SpanGranularity,
    /// Optional per-bucket top subjects (`{ kind, limit? }`). Omit to omit
    /// `SpanBucket.top`. For `by: "day"`, `by: "month"`, and `by: "day_hour"`,
    /// both `fromDate` and `toDate` are required and must span at most
    /// [`MAX_SPAN_TOP_BUCKETS`] (64) calendar buckets (64 days, 64 months, or
    /// 2 calendar days = 48 hours respectively, independent of the data). For
    /// `by: "year"` and `by: "hour"`, date bounds are optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<SpanTopParams>,
    /// Optional stacked layer breakdown. Omit for totals only (`series` and
    /// `bucket.layers` empty) for every selection. Valid combinations:
    /// `artist_first_played_year` with no `scope.subject`; `albums` with an
    /// artist `scope.subject`; `songs` with an album `scope.subject`. Any
    /// other combination (including any `layers` with a song subject) is
    /// refused as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<SpanLayers>,
}

/// One top subject inside a [`SpanBucket`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SpanTopItem {
    /// Canonical History reference, accepted verbatim as `scope.subject`.
    pub subject: HistorySubject,
    /// Display name of the artist, album, or song.
    pub name: String,
    /// Display artist name for albums and songs. Omitted for artists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_name: Option<String>,
    /// Canonical artist reference for albums and songs, when known, accepted
    /// verbatim as `scope.subject`. Omitted for artists, and for albums whose
    /// credited artist has no counted plays on them (such as compilations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// Picture for this item (for artists, the artist's portrait or else a
    /// record cover standing in for one; for albums, a cover; for songs, a
    /// cover from one of its albums), when the hub has one. Says nothing about
    /// whether the music is in the library (told only by `subject`). May differ
    /// between reads of the same subject (key caches on `imageId`, never on the
    /// subject), and a failed load must be treated as no picture. Omitted when
    /// no picture is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// For artists with an `imageId`: `true` if `imageId` is an artist
    /// portrait, `false` if it is a record cover standing in for one. Says
    /// nothing about library membership. Omitted when `imageId` is absent or
    /// for albums and songs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub portrait: Option<bool>,
    /// Stored dominant colour of `imageId`, when already measured. Never
    /// decoded during a History read and says nothing about library membership.
    /// Omitted when `imageId` is absent, close to grey, or not yet measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// Counted plays of this subject in this bucket.
    pub plays: u64,
}

/// One sub-series of a [`HistorySpan`]: an album (`layers: "albums"`), a song
/// (`layers: "songs"`), or an artist first-played-year cohort
/// (`layers: "artist_first_played_year"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SpanSeries {
    /// Canonical History reference, accepted verbatim as `scope.subject`.
    /// Omitted for all-music cohort series (`layers: "artist_first_played_year"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub subject: Option<HistorySubject>,
    /// Display name of the record or song, or the four-digit cohort year
    /// (`YYYY`) for `layers: "artist_first_played_year"`.
    pub name: String,
    /// Four-digit cohort year for all-music cohort series
    /// (`layers: "artist_first_played_year"`). Omitted for album and song series.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cohort_year: Option<i32>,
    /// Cover art for this series, when the hub has one. Says nothing about
    /// whether the music is in the library (told only by `subject`). May differ
    /// between reads of the same subject (key caches on `imageId`, never on the
    /// subject), and a failed load must be treated as no picture. Omitted when
    /// none is available or for all-music cohort series.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// Stored dominant colour of `imageId`, when already measured. Never
    /// decoded during a History read and says nothing about library membership.
    /// Omitted when `imageId` is absent, close to grey, or not yet measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// Total dated plays of this series within the span.
    pub plays: u64,
}

/// One series's play count inside a [`SpanBucket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SpanLayerPlays {
    /// Zero-based index into [`HistorySpan::series`].
    pub series: u32,
    /// Plays of that series in this bucket.
    pub plays: u64,
}

/// One non-empty year, month, day, day-hour, or local hour-of-day bucket in
/// [`HistorySpan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SpanBucket {
    /// Bucket label: `YYYY` when grouped by `year`, `YYYY-MM` by `month`,
    /// `YYYY-MM-DD` by `day`, `YYYY-MM-DDTHH` by `day_hour`, or `00`..`23`
    /// (local hour of day) by `hour`.
    pub period: String,
    /// Total counted plays in this bucket.
    pub plays: u64,
    /// Distinct local listening dates (`YYYY-MM-DD`) in this bucket.
    pub days: u64,
    /// UTC instant (Unix milliseconds) of the earliest counted, dated play in
    /// this bucket within `scope`. Always present on every non-empty bucket
    /// returned by `history.span` (only omitted if a bucket has no dated play).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub first_played_at_ms: Option<i64>,
    /// UTC offset in minutes of the earliest counted, dated play in this bucket
    /// in its own recorded zone (same convention as [`Play::utc_offset_minutes`]
    /// and [`HistorySession::started_utc_offset_minutes`]). Present whenever
    /// that play has a recorded zone (which holds for every dated play produced
    /// by ingestion or derivation, since `local_date_ymd` and
    /// `utc_offset_minutes` are populated together); omitted only if a bucket
    /// has no dated play, if a legacy or synthetic dated row carries no offset,
    /// or by servers before this field was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub first_utc_offset_minutes: Option<i32>,
    /// UTC instant (Unix milliseconds) of the latest counted, dated play in
    /// this bucket within `scope`. Always present on every non-empty bucket
    /// returned by `history.span` (only omitted if a bucket has no dated play).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_played_at_ms: Option<i64>,
    /// UTC offset in minutes of the latest counted, dated play in this bucket
    /// in its own recorded zone (same convention as [`Play::utc_offset_minutes`]
    /// and [`HistorySession::started_utc_offset_minutes`]). Present whenever
    /// that play has a recorded zone (which holds for every dated play produced
    /// by ingestion or derivation, since `local_date_ymd` and
    /// `utc_offset_minutes` are populated together); omitted only if a bucket
    /// has no dated play, if a legacy or synthetic dated row carries no offset,
    /// or by servers before this field was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_utc_offset_minutes: Option<i32>,
    /// Breakdown by [`HistorySpan::series`] when `layers` was requested (empty
    /// whenever `layers` was omitted). For `layers: "artist_first_played_year"`,
    /// each play credited to several artists is placed once in its
    /// first-credited (primary) artist's cohort so layers sum to `plays`; for
    /// `layers: "albums"`, plays with no album stay in `plays` without a layer;
    /// for `layers: "songs"`, unidentifiable unbound songs (empty artist or
    /// title key) stay in `plays` without a layer.
    pub layers: Vec<SpanLayerPlays>,
    /// Top subjects in this bucket when `top` was requested (at most
    /// `top.limit`, default 3), ordered by plays descending and then the shared
    /// History tie order (normalised name/title key, then artist key for albums
    /// and songs, then canonical tie ID). Omitted when `top` was not
    /// requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub top: Option<Vec<SpanTopItem>>,
}

/// Description of the selection scoped to `history.span` (`HistorySpan.about`),
/// present whenever `scope.subject` is given and resolves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SubjectSummary {
    /// Canonical History reference for the resolved subject (follows merges
    /// and library links), accepted verbatim as `scope.subject`. Present for
    /// artist, album, and song subjects; optional so non-music selections can
    /// be described by name, picture, colour, and breadcrumbs without a music
    /// identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub subject: Option<HistorySubject>,
    /// Display name of the artist, album, or song (canonical library name when
    /// linked; most-played spelling when unbound).
    pub name: String,
    /// Display artist name for albums and songs. Omitted for artists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_name: Option<String>,
    /// Canonical artist reference for albums and songs, when known, accepted
    /// verbatim as `scope.subject`. Omitted for artists, and for albums whose
    /// credited artist has no counted plays on them (such as compilations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// Primary album's display name for a song (most-played album across all
    /// time, falling back to earliest listed library release for bound songs).
    /// Omitted for artists, albums, and songs with no known album.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album_name: Option<String>,
    /// Canonical History reference for `albumName`, accepted verbatim as
    /// `scope.subject`. Omitted whenever `albumName` is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album_subject: Option<HistorySubject>,
    /// Picture for this subject (for artists, the artist's portrait or else a
    /// record cover standing in for one; for albums, a cover; for songs, a
    /// cover from one of its albums), when the hub has one. Says nothing about
    /// whether the music is in the library (told only by `subject`). May differ
    /// between reads of the same subject (key caches on `imageId`, never on the
    /// subject), and a failed load must be treated as no picture. Omitted when
    /// none is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// For artists with an `imageId`: `true` if `imageId` is an artist
    /// portrait, `false` if it is a record cover standing in for one. Says
    /// nothing about library membership. Omitted when `imageId` is absent or
    /// for albums and songs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub portrait: Option<bool>,
    /// Stored dominant colour of `imageId`, when already measured. Never
    /// decoded during a History read and says nothing about library membership.
    /// Omitted when `imageId` is absent, close to grey, or not yet measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
}

/// The result of `history.span`.
///
/// For the all-time monthly river (`by: "month"`, `layers:
/// "artist_first_played_year"`), a client lays out every calendar month from
/// the first listening month (`buckets[0].period`) through the later of the
/// hub's current month (`todayDate.slice(0, 7)`) and the latest eligible play's
/// month (`buckets[buckets.length - 1].period`), filling absent months with
/// zero plays (when `buckets` is empty, there is no dated history to draw).
/// That call covers months, cohort years, play amounts per month and cohort,
/// and the calendar range via `todayDate`; it does not carry the leading
/// artists per cohort (`StreamLayer.most`, `HistoryStream.artists`), which
/// only legacy `history.stream` has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySpan {
    /// Description of `scope.subject` when given and resolved (including when
    /// it has zero plays in the narrowed scope). Omitted when `scope.subject`
    /// is absent or names an unknown unbound key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<SubjectSummary>,
    /// The hub's current local calendar date (`YYYY-MM-DD`), so a client can
    /// lay out a dense calendar axis (such as the all-time monthly river from
    /// the first listening month through the later of the hub's current month
    /// and the latest eligible play's month) without a separate call.
    pub today_date: String,
    /// Total counted plays in the span (includes `undated` when no date bound
    /// or `timeOfWeek` filter is set).
    pub plays: u64,
    /// Distinct local listening dates (`YYYY-MM-DD`) in the span.
    pub days: u64,
    /// Earliest local date (`YYYY-MM-DD`) among dated plays in the span.
    /// Omitted when there are no dated plays in the span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_played_date: Option<String>,
    /// Latest local date (`YYYY-MM-DD`) among dated plays in the span.
    /// Omitted when there are no dated plays in the span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_date: Option<String>,
    /// Nearest local calendar date (`YYYY-MM-DD`) with a counted, dated,
    /// non-excluded, non-future play strictly before `scope.fromDate` (under
    /// the same `scope.subject` and `scope.timeOfWeek`). Computed only when the
    /// request gives both `scope.fromDate` and `scope.toDate`; omitted when
    /// either date bound was not given or when no earlier qualifying day
    /// exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_date: Option<String>,
    /// Nearest local calendar date (`YYYY-MM-DD`) with a counted, dated,
    /// non-excluded, non-future play strictly after `scope.toDate` (under the
    /// same `scope.subject` and `scope.timeOfWeek`). Computed only when the request
    /// gives both `scope.fromDate` and `scope.toDate`; omitted when either
    /// date bound was not given or when no later qualifying day exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_date: Option<String>,
    /// Counted plays without an eligible local date (undated, no zone, or
    /// stamped after now). Zero when a date bound or `timeOfWeek` filter is set.
    pub undated: u64,
    /// Non-empty year, month, day, day-hour, or hour buckets, in ascending
    /// order.
    pub buckets: Vec<SpanBucket>,
    /// Sub-series referenced by [`SpanBucket::layers`] when `layers` was
    /// requested: ordered by total plays descending for `albums` / `songs`
    /// (uncapped; with daily spans bounded to 366 days, album and song layers
    /// stay small), or chronologically by cohort year ascending for
    /// `artist_first_played_year`. Empty whenever `layers` was omitted.
    pub series: Vec<SpanSeries>,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// One album a song in `history.songs` was heard from ("also heard on").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SongAlbum {
    /// Canonical History reference for this album, accepted verbatim as
    /// `scope.subject`.
    pub subject: HistorySubject,
    /// Canonical History reference for this album's credited artist, accepted
    /// verbatim as `scope.subject`. Follows the `HeardAlbum.artistSubject`
    /// rule: omitted when the album is a compilation or its credited artist
    /// has no counted plays on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// Display name of this album's credited artist, when known (present even
    /// on compilations and re-credited records whose `artistSubject` is
    /// omitted). Omitted when no artist name is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_name: Option<String>,
    /// The album's display title.
    pub name: String,
    /// Cover art for this album, when the hub has one. Says nothing about
    /// whether the album is in the library (told only by `subject`). May differ
    /// between reads of the same subject (key caches on `imageId`, never on the
    /// subject), and a failed load must be treated as no picture. Omitted when
    /// none is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// Stored dominant colour of `imageId`, when already measured. Never
    /// decoded during a History read and says nothing about library membership.
    /// Omitted when `imageId` is absent, close to grey, or not yet measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// Counted plays of this song from this album in the queried period.
    pub plays: u64,
}

/// One song heard, ranked by recording when bound or by `(artistKey, titleKey)`
/// when unbound. Unbound plays with an empty artist key or empty title key stay
/// in listening totals (`history.stream`, `history.span`, `history.plays`,
/// `history.sessions`, `history.session`) and are omitted here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HeardSong {
    /// Canonical History reference for this song, accepted verbatim as
    /// `scope.subject`.
    pub subject: HistorySubject,
    /// Canonical History reference for the song's primary artist, when known,
    /// accepted verbatim as `scope.subject`. Omitted when no primary artist
    /// subject is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// Display title (library recording title, or most-played spelling).
    pub title: String,
    /// Display artist name.
    pub artist_name: String,
    /// Cover art for this song (from one of its albums), when the hub has one.
    /// Says nothing about whether the song is in the library (told only by
    /// `subject`). May differ between reads of the same subject (key caches on
    /// `imageId`, never on the subject), and a failed load must be treated as
    /// no picture. Omitted when none is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// Stored dominant colour of `imageId`, when already measured. Never
    /// decoded during a History read and says nothing about library membership.
    /// Omitted when `imageId` is absent, close to grey, or not yet measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// Up to [`MAX_SONG_ALBUMS`] (10) most-played albums this song was heard
    /// from in scope, ordered by plays descending and then the shared album
    /// tie order (normalised album title key ascending, then normalised artist
    /// key ascending, then canonical tie ID). The same cap applies wherever
    /// [`SongAlbum`] lists appear (`history.songs` and `history.search`).
    pub albums: Vec<SongAlbum>,
    /// Total number of distinct albums this song was heard from in scope when
    /// more than [`MAX_SONG_ALBUMS`] (10) existed and some were left out of
    /// `albums`. Omitted when all albums fit in `albums` or by servers before
    /// this field was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album_count: Option<u64>,
    /// How often and when.
    #[serde(flatten)]
    pub heard: Heard,
}

/// The result of `history.songs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HeardSongs {
    /// This page of songs.
    pub songs: Vec<HeardSong>,
    /// How many distinct songs matched in all.
    pub total: u64,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// How many sessions `history.sessions` returns when `limit` is omitted.
pub const DEFAULT_SESSIONS: u32 = 20;

/// Maximum number of sessions `history.sessions` returns in one call.
pub const MAX_SESSIONS: u32 = 50;

/// Number of neighbouring plays included on each side of a matching play in
/// `history.sessions` (merged when overlapping or adjacent).
pub const SESSION_MATCH_CONTEXT: u32 = 2;

/// Maximum plays returned for any single session in `history.sessions`.
pub const MAX_SESSION_PLAYS: u32 = 200;

/// Maximum plays returned across one `history.plays`, `history.sessions`, or
/// `history.session` response.
pub const MAX_PLAYS: u32 = 500;

/// Maximum number of preceding (or following) in-session plays walked to
/// resolve `sessionStartPlayId` or expand a listening session's boundaries.
///
/// Sessions of at most `MAX_SESSION_WALK + 1` (4,097) plays guarantee exact
/// identity, bounds, and totals everywhere. In a longer session, each
/// `history.sessions` expansion walks at most 4,096 plays each way and omits
/// unreached bounds and totals (`playCount`, `matchedCount`); overlapping
/// expansions are suppressed during paging so a client cannot infer from
/// `older`/`newer` cursors that it has seen every match in a session past
/// `MAX_SESSION_WALK` (two matches 4,097–8,192 plays apart can have the second
/// hidden by overlap suppression, while matches 8,193+ plays apart appear as
/// separate session entries).
pub const MAX_SESSION_WALK: u32 = 4_096;

/// One play in `history.plays`: a [`Play`] with its session identity and
/// first-ever marks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HistoryPlay {
    /// The play, in the same shape as `history.recent`.
    #[serde(flatten)]
    pub play: Play,
    /// Whether this play begins a new listening session (30 minutes or more
    /// after the previous play ended; never split at midnight). Always exact.
    pub session_start: bool,
    /// The `playId` of the play that started this play's listening session
    /// (equal to `playId` when `sessionStart` is `true`, and identical across
    /// every page, scope, and mode whenever the play lies within
    /// [`MAX_SESSION_WALK`] plays of its session start). Omitted when the
    /// session start lies more than [`MAX_SESSION_WALK`] plays earlier; never
    /// names a play whose `sessionStart` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub session_start_play_id: Option<PlayId>,
    /// Whether this play is the listener's earliest counted, dated play of its
    /// song across all time (`false` for uncounted, excluded, undated,
    /// zoneless, or future-dated plays, or when an earlier undated counted play
    /// of the song may exist).
    pub first_song_play: bool,
    /// Whether this play is the listener's earliest counted, dated play of its
    /// primary (first-credited) artist across all time (`false` for uncounted,
    /// excluded, undated, zoneless, or future-dated plays, or when an earlier
    /// undated counted play of the artist may exist).
    pub first_artist_play: bool,
}

/// The params of `history.plays`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryPlaysParams {
    /// Open a chronological window centered on this play. Omit for a standard
    /// newest-first or scoped listing. Cannot be combined with
    /// `scope.fromDate`, `scope.toDate`, `scope.timeOfWeek`, `before`, or `after`
    /// (may be combined with `scope.subject`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub around_play_id: Option<PlayId>,
    /// Shared time and music scope (dates, time-of-week, and optional artist,
    /// album, or song). Omit for all plays across all time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<HistoryScope>,
    /// Load plays strictly older than this cursor (cannot be combined with
    /// `after` or `aroundPlayId`). Omit on the initial landing page.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_cursor_opt"
    )]
    pub before: Option<PlayCursor>,
    /// Load plays strictly newer than this cursor (cannot be combined with
    /// `before` or `aroundPlayId`). Omit on the initial landing page.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_cursor_opt"
    )]
    pub after: Option<PlayCursor>,
    /// How many plays to return (1 to [`MAX_PLAYS`], default 50 when omitted;
    /// `0` is refused as `invalid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The result of `history.plays`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryPlays {
    /// Plays in chronological order (oldest first).
    pub plays: Vec<HistoryPlay>,
    /// Cursor to pass as `before` to load older plays. Omitted when no older
    /// plays exist in scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older: Option<PlayCursor>,
    /// Cursor to pass as `after` to load newer plays. Omitted when no newer
    /// plays exist in scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer: Option<PlayCursor>,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// One play inside a listening session returned by `history.sessions` or
/// `history.session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HistorySessionPlay {
    /// The play, with its session identity and first-ever marks, flattened to
    /// one flat object on the wire.
    #[serde(flatten)]
    pub play: HistoryPlay,
    /// Informational zero-based index of this play inside its listening
    /// session, when the session start lies within [`MAX_SESSION_WALK`] plays;
    /// omitted beyond. Clients draw collapsed sessions from the gap fields
    /// (`HistorySession.omittedBefore`, row-level `omittedBefore`, and
    /// `HistorySession.omittedAfter`), not from `position`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub position: Option<u64>,
    /// Exact count of plays in this session omitted between the previous
    /// returned match window and this play in `history.sessions`. Omitted when
    /// no plays were skipped immediately before this row, and always omitted on
    /// the first row of a session (leading omitted plays live on
    /// `HistorySession.omittedBefore`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub omitted_before: Option<u64>,
    /// Whether this play is of the requested `subject` (identical in
    /// `history.sessions` and `history.session`; omitted when no `subject` was
    /// given).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub matched: Option<bool>,
}

/// One listening session returned by `history.sessions`, carrying its header
/// and nested plays (either each matching play with up to
/// [`SESSION_MATCH_CONTEXT`] neighbours on either side when `scope.subject` is
/// set; or, when `scope.subject` is omitted, up to [`MAX_SESSION_PLAYS`] plays
/// starting at the session start when within [`MAX_SESSION_WALK`] plays, or
/// from the earliest play reached by the backward walk—or `aroundPlayId`—when
/// reached past [`MAX_SESSION_WALK`]).
///
/// **Over-long sessions (> 4,097 plays):** Each expansion walks at most
/// [`MAX_SESSION_WALK`] (4,096) plays in each direction from its anchor and
/// omits `playCount`, `matchedCount`, and any unreached side's bounds
/// (`omittedBefore`/`omittedAfter` absent means unknown, while `0` means
/// closed). In such a session a client cannot infer from `older`/`newer`
/// cursors that it has seen every match, because overlapping ±4,096 expansions
/// are suppressed during paging (which can hide a second match 4,097–8,192
/// plays away, while matches 8,193+ plays apart appear as separate entries).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySession {
    /// The `playId` of the play that started this listening session. Omitted
    /// when the session's start lies more than [`MAX_SESSION_WALK`] plays
    /// earlier from the expansion anchor (`omittedBefore` is absent); never
    /// names a play whose `sessionStart` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_start_play_id: Option<PlayId>,
    /// Total plays in the entire session (counted and uncounted, including
    /// omitted plays). Omitted when the session extends beyond
    /// [`MAX_SESSION_WALK`] plays in either direction from the expansion
    /// anchor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<u64>,
    /// Total plays of `scope.subject` in this session (across the whole
    /// session, regardless of date bounds or `timeOfWeek`). Omitted when no
    /// `scope.subject` was given, or when the session extends beyond
    /// [`MAX_SESSION_WALK`] plays in either direction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_count: Option<u64>,
    /// Start instant of the first play in the session. Omitted for an undated
    /// single-play session or when the session start lies beyond
    /// [`MAX_SESSION_WALK`] plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    /// Local calendar date (`YYYY-MM-DD`) of the session's first play in its
    /// own zone. Omitted when the session start lies beyond [`MAX_SESSION_WALK`]
    /// plays or the first play has no local date. Clients use this directly to
    /// file sessions and label "continued from …" across midnight and
    /// daylight-saving transitions even when leading plays are omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_date: Option<String>,
    /// UTC offset in minutes of the session's first play in its own zone (same
    /// convention as [`Play::utc_offset_minutes`]). Omitted when the session
    /// start lies beyond [`MAX_SESSION_WALK`] plays or the first play has no
    /// zone. Allows formatting `startedAtMs` in the start play's offset across
    /// daylight-saving transitions when leading plays are omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_utc_offset_minutes: Option<i32>,
    /// Estimated end instant of the last play in the session (following the
    /// session-gap rule: `playedAtMs + playedMs`, falling back to
    /// `durationMs`, then `playedAtMs`). Omitted for an undated single-play
    /// session or when the session end lies beyond [`MAX_SESSION_WALK`] plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    /// Exact count of plays in this session omitted before the first returned
    /// play, present whenever known—including `0` when no leading plays were
    /// omitted. Absent means unknown (the session start lies beyond
    /// [`MAX_SESSION_WALK`] plays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_before: Option<u64>,
    /// Exact count of plays in this session omitted after the last returned
    /// play, present whenever known—including `0` when no trailing plays were
    /// omitted. Absent means unknown (the session end lies beyond
    /// [`MAX_SESSION_WALK`] plays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_after: Option<u64>,
    /// Returned plays of this session in chronological order (oldest first).
    pub plays: Vec<HistorySessionPlay>,
}

/// The params of `history.sessions`.
///
/// Sessions of at most `MAX_SESSION_WALK + 1` (4,097) plays are exact. In a
/// longer session, each expansion walks at most [`MAX_SESSION_WALK`] (4,096)
/// plays in each direction, and overlapping expansions are suppressed during
/// paging so a client cannot infer from `older`/`newer` cursors that it has
/// seen every match in that session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySessionsParams {
    /// Shared time and music scope. Omit for all music across all dates. When
    /// `subject` is set, returns sessions containing it with
    /// ±[`SESSION_MATCH_CONTEXT`] neighbours around each match and `matched`
    /// flagged on every play; when `subject` is omitted, returns whole sessions
    /// in scope with their leading plays up to [`MAX_SESSION_PLAYS`] and
    /// `matched`/`matchedCount` omitted. `fromDate` and `toDate` pick the
    /// landing range and cannot be combined with `before`, `after`, or
    /// `aroundPlayId`; returned `older`/`newer` cursors always page across all
    /// dates (even when the landing range is empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<HistoryScope>,
    /// Center on the session containing this play. Omit for a standard
    /// newest-first or date-range landing. Cannot be combined with
    /// `scope.fromDate`, `scope.toDate`, `before`, or `after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub around_play_id: Option<PlayId>,
    /// Load sessions strictly older than this cursor (cannot be combined with
    /// `after`, `aroundPlayId`, `scope.fromDate`, or `scope.toDate`). Omit on
    /// the initial landing page.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_cursor_opt"
    )]
    pub before: Option<PlayCursor>,
    /// Load sessions strictly newer than this cursor (cannot be combined with
    /// `before`, `aroundPlayId`, `scope.fromDate`, or `scope.toDate`). Omit on
    /// the initial landing page.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_cursor_opt"
    )]
    pub after: Option<PlayCursor>,
    /// How many sessions to return (1 to [`MAX_SESSIONS`], default
    /// [`DEFAULT_SESSIONS`] when omitted; `0` is refused as `invalid`).
    /// Responses also stop on a session boundary at [`MAX_PLAYS`] total plays
    /// while always returning at least one session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The result of `history.sessions`.
///
/// For any session longer than `MAX_SESSION_WALK + 1` (4,097) plays, a client
/// cannot infer from `older`/`newer` cursors that it has seen every match in
/// that session: each expansion walks at most [`MAX_SESSION_WALK`] (4,096)
/// plays in each direction and overlapping expansions are suppressed during
/// paging (hiding a second match 4,097–8,192 plays away).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySessions {
    /// Listening sessions in chronological order (oldest first), each carrying
    /// its own header and nested plays.
    pub sessions: Vec<HistorySession>,
    /// Cursor to pass as `before` (without date bounds) to load older sessions
    /// for the same subject. Omitted when no older sessions exist across all
    /// dates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older: Option<PlayCursor>,
    /// Cursor to pass as `after` (without date bounds) to load newer sessions
    /// for the same subject. Omitted when no newer sessions exist across all
    /// dates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer: Option<PlayCursor>,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// The params of `history.session`.
///
/// Exactly one of `playId`, `beforePlayId`, or `afterPlayId` is required:
/// `playId` opens the session, while `beforePlayId` or `afterPlayId` pages
/// exclusively from any play in its session (without needing a server-issued
/// cursor, so clients can expand leading, middle, or trailing gaps in place).
/// Optional `untilPlayId` bounds a `beforePlayId` or `afterPlayId` walk to an
/// exclusive far-side edge play (for example, the opposite side of a collapsed
/// middle gap) without overlapping already-shown windows; `untilPlayId` cannot
/// be combined with `playId`. Sending `playId` together with an anchor,
/// sending none of them, or sending both `beforePlayId` and `afterPlayId` is
/// `invalid`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySessionParams {
    /// Any `playId` belonging to the listening session to open (for example
    /// `session.sessionStartPlayId ?? session.plays[0].playId`). Required when
    /// neither `beforePlayId` nor `afterPlayId` is given; must be omitted when
    /// paging with `beforePlayId` or `afterPlayId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_id: Option<PlayId>,
    /// Optional subject used to flag `matched` on each play in the session
    /// (same meaning as in `history.sessions`). Omit to omit `matched` and
    /// `matchedCount`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_history_subject_opt"
    )]
    pub subject: Option<HistorySubject>,
    /// Exclusive upper anchor: load up to `limit` plays strictly before this
    /// play in its listening session (cannot be combined with `playId` or
    /// `afterPlayId`). Omit unless paging backward from an anchor. May be any
    /// loaded play in the session or a previous page's `olderPlayId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_play_id: Option<PlayId>,
    /// Exclusive lower anchor: load up to `limit` plays strictly after this
    /// play in its listening session (cannot be combined with `playId` or
    /// `beforePlayId`). Omit unless paging forward from an anchor. May be any
    /// loaded play in the session or a previous page's `newerPlayId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_play_id: Option<PlayId>,
    /// Optional exclusive far-side stop anchor when expanding a middle gap with
    /// `beforePlayId` or `afterPlayId` (cannot be combined with `playId`). Omit
    /// for an unbounded walk to the session end. With `afterPlayId`, must lie
    /// strictly after `afterPlayId` and stops before `untilPlayId`; with
    /// `beforePlayId`, must lie strictly before `beforePlayId` and stops after
    /// `untilPlayId`. Never crosses a session boundary even if `untilPlayId`
    /// belongs to another session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_play_id: Option<PlayId>,
    /// How many plays to return on this page (1 to [`MAX_PLAYS`], default
    /// [`MAX_PLAYS`] when omitted; `0` is refused as `invalid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The result of `history.session`.
///
/// Sessions of any length page cleanly to both true ends via `olderPlayId` and
/// `newerPlayId`. When a session extends beyond [`MAX_SESSION_WALK`] (4,096)
/// plays in either direction from the requested anchor, unreached bounds and
/// totals (`playCount`, `matchedCount`, `omittedBefore`, `omittedAfter`) are
/// omitted rather than guessed (absent means unknown; `0` means closed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySessionPage {
    /// The `playId` of the play that started this listening session, when
    /// within [`MAX_SESSION_WALK`] plays of session start. Omitted when the
    /// session start lies beyond [`MAX_SESSION_WALK`] plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_start_play_id: Option<PlayId>,
    /// Total plays in the session when the complete session fits within
    /// [`MAX_SESSION_WALK`] plays (present on the initial open). Omitted on
    /// anchor pages or when either end lies beyond [`MAX_SESSION_WALK`] plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<u64>,
    /// Total plays of `subject` in the session when `subject` was given and
    /// the complete session fits within [`MAX_SESSION_WALK`] plays (present on
    /// the initial open). Omitted when `subject` was omitted, on anchor pages,
    /// or when either end lies beyond [`MAX_SESSION_WALK`] plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_count: Option<u64>,
    /// Start instant of the session when the session start is known. Omitted
    /// for an undated single-play session or when the session start lies beyond
    /// [`MAX_SESSION_WALK`] plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    /// Local calendar date (`YYYY-MM-DD`) of the session's first play in its
    /// own zone. Omitted when the session start lies beyond [`MAX_SESSION_WALK`]
    /// plays or the first play has no local date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_date: Option<String>,
    /// UTC offset in minutes of the session's first play in its own zone.
    /// Omitted when the session start lies beyond [`MAX_SESSION_WALK`] plays or
    /// the first play has no zone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_utc_offset_minutes: Option<i32>,
    /// Estimated end instant of the session when the session end is known.
    /// Omitted for an undated single-play session, on `beforePlayId` pages, on
    /// `afterPlayId` pages stopped by `untilPlayId`, or when the session end
    /// lies beyond [`MAX_SESSION_WALK`] plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    /// Exact count of plays remaining before the first returned play in the
    /// requested span (to the session start, or to `untilPlayId` when paging
    /// backward with `beforePlayId` and `untilPlayId`), present whenever
    /// known—including `0`. Absent means unknown (the bound lies beyond
    /// [`MAX_SESSION_WALK`] plays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_before: Option<u64>,
    /// Exact count of plays remaining after the last returned play in the
    /// requested span (to the session end, or to `untilPlayId` when paging
    /// forward with `afterPlayId` and `untilPlayId`), present whenever
    /// known—including `0`. Absent means unknown (the bound lies beyond
    /// [`MAX_SESSION_WALK`] plays or was not walked on an unbounded
    /// `beforePlayId` page).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_after: Option<u64>,
    /// Plays on this page in chronological order (oldest first).
    pub plays: Vec<HistorySessionPlay>,
    /// Play ID to pass as `beforePlayId` (keeping `untilPlayId` when paging a
    /// bounded gap) to load earlier plays in the requested span. Omitted when
    /// no earlier plays remain in the requested span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_play_id: Option<PlayId>,
    /// Play ID to pass as `afterPlayId` (keeping `untilPlayId` when paging a
    /// bounded gap) to load later plays in the requested span. Omitted when no
    /// later plays remain in the requested span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer_play_id: Option<PlayId>,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// Direction for `history.neighbors`: the nearest counted, non-excluded song
/// played after (`next`) or before (`previous`) the target song within the same
/// listening session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum NeighborDirection {
    /// Nearest counted, non-excluded song played after the target song in the
    /// same session.
    Next,
    /// Nearest counted, non-excluded song played before the target song in the
    /// same session.
    Previous,
}

/// How `history.neighbors` orders neighbouring songs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum NeighborOrder {
    /// Most same-session transitions first (default). Ties break in the shared
    /// song tie order (normalised title key, normalised artist key, canonical
    /// tie ID).
    #[default]
    Transitions,
    /// Most distinct local listening dates of the target song's plays that
    /// produced transitions first.
    Days,
    /// Earliest target-play transition date first.
    First,
    /// Latest target-play transition date first.
    Last,
}

/// The params of `history.neighbors`. Returns [`NeighborSongs`], where each row
/// carries transition counts and target-play date bounds (`transitions`,
/// `days`, `firstTransitionDate`, `lastTransitionDate`) alongside the neighbour
/// song's own all-time facts (`lifetimePlays`, `lifetimeFirstPlayedDate`,
/// `lifetimeLastPlayedDate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryNeighborsParams {
    /// Shared time and music scope. `scope.subject` is required and must be a
    /// `song` subject (`recordingId` or `(artistKey, titleKey)`).
    pub scope: HistoryScope,
    /// Whether to rank the nearest counted, non-excluded songs played after
    /// (`next`) or before (`previous`) the target song in the same listening
    /// session.
    pub direction: NeighborDirection,
    /// The order. Most transitions (`transitions`) first when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<NeighborOrder>,
    /// How many to give (1 to [`MAX_SONGS`] (500), default [`DEFAULT_HEARD`]
    /// when omitted; `0` and values above [`MAX_SONGS`] are refused as
    /// `invalid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// How many to pass over first. `0` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
}

/// One neighbouring song returned by `history.neighbors`: a song played
/// immediately after (`next`) or before (`previous`) the target song within
/// the same listening session (passing over uncounted and excluded plays, and
/// omitting self-transitions without looking further).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NeighborSong {
    /// Canonical History reference, accepted verbatim as `scope.subject`.
    pub subject: HistorySubject,
    /// Canonical artist reference, when known, accepted verbatim as
    /// `scope.subject`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// Song title: canonical library title, or spelling played most.
    pub title: String,
    /// Display artist name.
    pub artist_name: String,
    /// Cover picture from the song's most-transitioned album that has one (or
    /// its recording's library cover), when the hub has one. Says nothing about
    /// whether the music is in the library (told only by `subject`). May differ
    /// between reads of the same subject (key caches on `imageId`, never on the
    /// subject), and a failed load must be treated as no picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// Stored dominant colour of `imageId`, when already measured. Never
    /// decoded during a History read and says nothing about library membership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// Number of same-session transitions following (`next`) or preceding
    /// (`previous`) the target song in scope.
    pub transitions: u64,
    /// Distinct local listening dates (`YYYY-MM-DD`) of the target song's plays
    /// that produced these transitions.
    pub days: u64,
    /// Earliest local date (`YYYY-MM-DD`) of a target play that produced a
    /// transition to or from this song in scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub first_transition_date: Option<String>,
    /// Latest local date (`YYYY-MM-DD`) of a target play that produced a
    /// transition to or from this song in scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_transition_date: Option<String>,
    /// Total counted, non-excluded plays of this neighbour song across all time
    /// (dated and undated alike, independent of `scope`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub lifetime_plays: Option<u64>,
    /// Earliest local date (`YYYY-MM-DD`) among all counted, dated plays of
    /// this neighbour song across all time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub lifetime_first_played_date: Option<String>,
    /// Latest local date (`YYYY-MM-DD`) among all counted, dated plays of this
    /// neighbour song across all time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub lifetime_last_played_date: Option<String>,
}

/// The result of `history.neighbors`: neighbouring songs ranked by same-session
/// transitions with the target song in scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NeighborSongs {
    /// This page of neighbouring songs.
    pub songs: Vec<NeighborSong>,
    /// How many distinct neighbouring songs matched before paging.
    pub total: u64,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// Default number of matches per kind returned by `history.search`.
pub const DEFAULT_HISTORY_SEARCH: u32 = 5;

/// Maximum number of matches per kind returned by `history.search`.
pub const MAX_HISTORY_SEARCH: u32 = 20;

/// The params of `history.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistorySearchParams {
    /// Text to search for. Matched on History's normalised keys; empty or
    /// whitespace-only queries (with no normalised words) return empty lists.
    pub query: String,
    /// Optional time scope (`fromDate`, `toDate`, `timeOfWeek`) narrowing matches and
    /// play counts to that period. Omit for all time. `scope.subject` is not
    /// allowed and is refused as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub scope: Option<HistoryScope>,
    /// Maximum results per kind (1 to [`MAX_HISTORY_SEARCH`], default
    /// [`DEFAULT_HISTORY_SEARCH`] when omitted; `0` is refused as `invalid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<u32>,
}

/// Total number of matching entities per kind with at least one counted play
/// in scope for `history.search`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HistorySearchTotals {
    /// Total matching artists with at least one counted play in scope.
    pub artists: u64,
    /// Total matching albums with at least one counted play in scope.
    pub albums: u64,
    /// Total matching songs with at least one counted play in scope.
    pub songs: u64,
}

/// The result of `history.search`: matching artists, albums, and songs that
/// have at least one counted play in scope, ordered within each kind with
/// exact normalised name matches first, then plays in scope descending and the
/// shared History tie order (normalised name or title key, then artist key for
/// albums and songs, then canonical tie ID). Unbound songs with an empty artist
/// or title key (and unbound artists or albums with an empty key) are not
/// subjects and are omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HistorySearchResults {
    /// Matching artists with at least one counted play in scope, exact name
    /// matches first, then plays descending.
    pub artists: Vec<HeardArtist>,
    /// Matching albums with at least one counted play in scope, exact title
    /// matches first, then plays descending.
    pub albums: Vec<HeardAlbum>,
    /// Matching songs with at least one counted play in scope, exact title
    /// matches first, then plays descending.
    pub songs: Vec<HeardSong>,
    /// Exact total number of matches per kind with at least one counted play
    /// in scope (before truncation to `limit`).
    pub totals: HistorySearchTotals,
    /// The library revision this was read at.
    pub library_revision: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Id, ReleaseGroupId};
    use serde_json::json;

    #[test]
    fn history_album_params_rejects_unknown_fields_and_nested_album_ref() {
        let top_err = serde_json::from_value::<HistoryAlbumParams>(json!({
            "artistKey": "artist",
            "bogus": true,
        }))
        .unwrap_err();
        assert!(top_err.to_string().contains("bogus"), "{top_err}");

        let nested_err = serde_json::from_value::<HistoryAlbumParams>(json!({
            "ref": {
                "type": "release_group",
                "id": ReleaseGroupId::from(Id::from_bytes([1; 16])),
                "futureNote": "v17",
            }
        }))
        .unwrap_err();
        assert!(
            nested_err.to_string().contains("futureNote"),
            "{nested_err}"
        );
    }

    #[test]
    fn history_scope_rejects_unknown_fields_while_subject_stays_tolerant_in_answers() {
        let top_err = serde_json::from_value::<HistoryScope>(json!({
            "subject": { "type": "artist", "key": "ada", "bogus": true }
        }))
        .unwrap_err();
        assert!(top_err.to_string().contains("bogus"), "{top_err}");

        let nested_err = serde_json::from_value::<HistoryScope>(json!({
            "subject": {
                "type": "album",
                "ref": {
                    "type": "release_group",
                    "id": ReleaseGroupId::from(Id::from_bytes([1; 16])),
                    "futureNote": "v21",
                }
            }
        }))
        .unwrap_err();
        assert!(
            nested_err.to_string().contains("futureNote"),
            "{nested_err}"
        );

        let tolerant: HistorySubject = serde_json::from_value(json!({
            "type": "album",
            "ref": {
                "type": "release_group",
                "id": ReleaseGroupId::from(Id::from_bytes([1; 16])),
                "futureNote": "v21",
            },
            "extraInAnswer": 1,
        }))
        .unwrap();
        assert_eq!(
            tolerant,
            HistorySubject::album_group(Id::from_bytes([1; 16]).into())
        );
    }
}

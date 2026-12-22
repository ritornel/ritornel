//! Reading history: recent listening, "on this day", the reads of what was
//! heard and when, and the rebuild of the derived tables.
//!
//! A comment here says what its own type or field holds: its range, its
//! default, what it refuses and what its absence means. What the reads share
//! (scope, subjects, paging, answer size and compatibility) is under "History
//! reads" in docs/internals/contract.md. How the server answers them is under
//! "Queries" and "Incremental updates and rebuilds" in
//! docs/internals/history.md.
//!
//! What a page says of your history with an artist or an album is one call
//! each, `history.artist` and `history.album`, answered with a [`HistoryOf`]:
//! the sentence in its banner and the plays by year for its picture ("Album
//! and artist pages" in docs/internals/desktop.md). What Lean back says about
//! the song that is playing is `history.recording`, answered with a
//! [`RecordingHistory`].
//!
//! Every artist and every album heard, with files or not, are listed by
//! `history.artists` and `history.albums`. One that has no files is named by
//! its key, which the two page calls also take ("History by artist and album"
//! in docs/internals/history.md).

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
    /// The play's song, as a subject that History reads take. Left out for an
    /// unbound play with no title, or with an empty artist or title key, which
    /// has no subject ("Subjects" in docs/internals/contract.md), and by
    /// servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song_subject: Option<HistorySubject>,
    /// The play's first-credited artist, as a subject that History reads take.
    /// Left out when the play names no artist or an unbound artist's key is
    /// empty, and by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_subject: Option<HistorySubject>,
    /// The play's album, as a subject that History reads take. Left out when no
    /// album is known or an unbound album has an empty artist key or album key,
    /// and by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_subject: Option<HistorySubject>,
    /// A picture for the play's record ("Pictures and colours" in
    /// docs/internals/contract.md). Left out when the hub has none, and by
    /// servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// The colour stored for `imageId`. Left out when none is stored or the
    /// picture is close to grey, and by servers before contract 20.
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
    /// How many plays. The default is 20. `0` is read as 1, and more than
    /// [`MAX_PLAYS`] (500) as 500.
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
    /// Where the next page begins. There when this page was full, and when it
    /// stopped short because the rest would not fit ("Answer size" in
    /// docs/internals/contract.md).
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

/// The result of `history.onThisDay`: the plays that count on that day of any
/// year, newest first. All of them, however large that is ("Answer size" in
/// docs/internals/contract.md).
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

/// How `history.artists`, `history.albums`, and `history.songs` order what they
/// list. Rows of equal rank come in the order "Tie order" in
/// docs/internals/contract.md gives.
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

/// A filter by local weekday and by local hour of the day, each in the play's
/// own zone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct TimeOfWeek {
    /// The local weekdays to keep. Omit for every day. An empty list is refused
    /// as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekdays: Option<Vec<Weekday>>,
    /// The first local hour to keep, `0` to `23`. Give it with `toHour`, or
    /// omit both for every hour: one without the other, or an hour over `23`,
    /// is refused as `invalid`. When it is greater than `toHour`, the hours
    /// kept wrap past midnight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hour: Option<u8>,
    /// The last local hour to keep, `0` to `23`, itself included. Given with
    /// `fromHour` or not at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_hour: Option<u8>,
}

/// The part of the history a read is narrowed to: a range of dates, a time of
/// week and one subject. Each is optional, and a scope with none of them is all
/// music over all time. "Scope" in docs/internals/contract.md says which read
/// takes which part.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryScope {
    /// The first local date to keep, as `YYYY-MM-DD`, itself included. Omit for
    /// no lower bound. A date that does not exist, or one after `toDate`, is
    /// refused as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_date: Option<String>,
    /// The last local date to keep, as `YYYY-MM-DD`, itself included. Omit for
    /// no upper bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_date: Option<String>,
    /// Keep only plays on these local weekdays and hours. Omit for every
    /// weekday and hour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_of_week: Option<TimeOfWeek>,
    /// Keep only the plays of one artist, album or song. Omit for all music.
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

/// Keeps, of the artists, albums or songs in scope, those whose whole history
/// has one shape.
///
/// A filter measures all of an entity's own counted plays. The scope's dates
/// say what "in the scope" and "before the scope" mean, and `scope.subject` and
/// `scope.timeOfWeek` are ignored, though they do narrow the dates a row shows.
/// A client therefore cannot work a filter out again from a row ("Ranked lists"
/// in docs/internals/contract.md).
///
/// A filter decides from the plays whose dates are known, and leaves an entity
/// out wherever another play could change the answer: when the entity has a
/// play stamped after now, and when a play of unknown date could have fallen
/// where it matters ("Ranked lists" in docs/internals/history.md says between
/// which dates such a play may have fallen). A year is a calendar year, and one
/// counted from 29 February ends on 28 February.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HeardFilter {
    /// First played within the scope's dates: the entity's earliest dated play
    /// is from `scope.fromDate` through `scope.toDate`, and no play of unknown
    /// date could be earlier than `fromDate`. It needs `scope.fromDate`, and is
    /// refused as `invalid` without it.
    New,
    /// Played within the scope's dates after at least [`CAME_BACK_GAP_YEARS`]
    /// (1) calendar year away: the entity's last play before `scope.fromDate`
    /// and its first play from `fromDate` through `scope.toDate` are at least
    /// that far apart, and no play of unknown date could fall between them or
    /// move either across the one-year line. It needs `scope.fromDate`, and is
    /// refused as `invalid` without it or with `scope.timeOfWeek`.
    /// `scope.subject` is allowed.
    CameBack,
    /// Played only within the scope's dates: the entity has at least
    /// [`ONLY_THEN_MIN_PLAYS`] (3) counted plays over all time, and every dated
    /// one, and every date a play of unknown date could have, is from
    /// `scope.fromDate` through `scope.toDate`. It needs one of those two
    /// dates, and is refused as `invalid` with neither.
    OnlyThen,
    /// Not played for at least [`GONE_QUIET_YEARS`] (5) calendar years: every
    /// dated play of the entity, and every date a play of unknown date could
    /// have, is five years before the server's local today or earlier. Allowed
    /// with any scope, all time included.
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
    /// How many rows. [`DEFAULT_HEARD`] (100) when left out. `history.artists`
    /// and `history.albums` read more than [`MAX_HEARD`] (1,000) as 1,000, and
    /// answer `0` with an empty page and its `total`. `history.songs` refuses
    /// `0` and more than [`MAX_SONGS`] (500) as `invalid`. With `seriesBy`,
    /// each of the three refuses more than [`MAX_SERIES_LIMIT`] (100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// How many to pass over first, and `0` when left out. For the next page,
    /// add the number of rows received, which can be fewer than `limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
    /// The scope. Omit for all music over all time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 20)))]
    pub scope: Option<HistoryScope>,
    /// Keep only the entities whose whole history has one shape
    /// ([`HeardFilter`]). Omit for no filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 20)))]
    pub filter: Option<HeardFilter>,
    /// Give each row its plays by period, as `series`. Omit for no series. It
    /// needs a `limit` of at most [`MAX_SERIES_LIMIT`] (100). `day` also needs
    /// `scope.fromDate` and `scope.toDate` covering at most [`MAX_SERIES_DAYS`]
    /// (366) days, both ends counted, and `day_hour` needs both covering at
    /// most [`MAX_SPAN_DAY_HOUR_DAYS`] (64). A request outside these is refused
    /// as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 20)))]
    pub series_by: Option<SpanGranularity>,
}

/// How many artists or albums a History list gives when not told.
pub const DEFAULT_HEARD: u32 = 100;

/// The most `history.artists` or `history.albums` gives in one call.
pub const MAX_HEARD: u32 = 1000;

/// The most `history.songs` or `history.neighbors` gives in one call. A larger
/// `limit` is refused as `invalid`.
pub const MAX_SONGS: u32 = 500;

/// The most [`SongAlbum`]s a [`HeardSong`] lists, in `history.songs` and
/// `history.search` alike.
pub const MAX_SONG_ALBUMS: u32 = 10;

/// How often an artist, an album or a song was played, and when: its plays that
/// count and are not excluded.
///
/// `plays`, `days`, `firstPlayedDate`, `lastPlayedDate` and `series` are of the
/// plays in the request's scope. The three `lifetime` fields and
/// `lastPlayedBeforeScope` are of all the entity's plays, and `scope.subject`
/// and `scope.timeOfWeek` do not narrow them ("Ranked lists" in
/// docs/internals/contract.md).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Heard {
    /// The plays in scope.
    pub plays: u64,
    /// The local date of the first dated play in scope, as `YYYY-MM-DD`. Left
    /// out when no play in scope is dated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_played_date: Option<String>,
    /// The local date of the last dated play in scope, as `YYYY-MM-DD`. Left
    /// out when no play in scope is dated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_date: Option<String>,
    /// On how many distinct local dates it was played in scope, by its dated
    /// plays. Left out by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<u64>,
    /// All its counted plays, dated or not, whatever the scope. Left out by
    /// servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime_plays: Option<u64>,
    /// The local date of the first of all its dated plays, as `YYYY-MM-DD`,
    /// whatever the scope. Left out when it has no dated play, and by servers
    /// before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime_first_played_date: Option<String>,
    /// The local date of the last of all its dated plays, as `YYYY-MM-DD`,
    /// whatever the scope. Left out when it has no dated play, and by servers
    /// before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime_last_played_date: Option<String>,
    /// The local date of the last of all its dated plays before
    /// `scope.fromDate`, as `YYYY-MM-DD`. Left out when the request gives no
    /// `scope.fromDate` or no dated play is earlier, and by servers before
    /// contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_before_scope: Option<String>,
    /// Its plays in scope by period, oldest period first, with no entry for a
    /// period that has none: the counts `history.span` gives for it under the
    /// same scope. There only when the request gave `seriesBy`.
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
    /// The artist, as a subject that History reads take. Left out by servers
    /// before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub subject: Option<HistorySubject>,
    /// The artist's portrait, or a record cover standing in for one ("Pictures
    /// and colours" in docs/internals/contract.md). Left out when the hub has
    /// neither, and by servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// Whether `imageId` is a portrait and not a cover standing in for one.
    /// There whenever `imageId` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub portrait: Option<bool>,
    /// The colour stored for `imageId`. Left out when none is stored or the
    /// picture is close to grey, and by servers before contract 20.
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
    /// This page of them. It can hold fewer than `limit` while there are more
    /// ("Answer size" in docs/internals/contract.md).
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
    /// The album, as a subject that History reads take. Left out by servers
    /// before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub subject: Option<HistorySubject>,
    /// The album's credited artist, as a subject that History reads take. There
    /// only when that artist has a counted play on this album, so a compilation
    /// has none ("Subjects" in docs/internals/contract.md). Left out by servers
    /// before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// The album's cover ("Pictures and colours" in
    /// docs/internals/contract.md). Left out when the hub has none, and by
    /// servers before contract 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// The colour stored for `imageId`. Left out when none is stored or the
    /// picture is close to grey, and by servers before contract 20.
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
    /// This page of them. It can hold fewer than `limit` while there are more
    /// ("Answer size" in docs/internals/contract.md).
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

/// The result of `history.stream`: the listener's whole history by month, in
/// layers by the year each artist was first heard, with the artists that lead
/// each layer.
///
/// Legacy. Clients before contract 20 draw it, and it keeps its shape for them.
/// "Compatibility" in docs/internals/contract.md says what `history.span` gives
/// in its place, and what only this read has.
///
/// Each month holds the counted plays whose local date is in it and whose
/// instant is at or before now. The months run through the later of the
/// server's current month and the latest month with such a play, which is the
/// later one when a listener east of UTC has plays in a month the server's
/// clock has not reached. Each play is in one layer, that of its first-credited
/// artist.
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
    /// Always zero: no day's plays are left out. It stays for clients that
    /// require the field.
    pub days_left_out: u64,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// One artist, album or song in History, with files in the library or not.
///
/// A subject has one of two forms and never both. A library subject carries the
/// library's ID: `artistId`, `ref` or `recordingId`. A key subject carries the
/// keys of a name that was heard, and names music linked to nothing in the
/// library: `key` for an artist, `artistKey` and `key` for an album,
/// `artistKey` and `titleKey` for a song. The server writes the library form
/// whenever the music is in the library.
///
/// Keys are opaque. A client passes a subject back as it came, never reads or
/// builds a key, and keeps a library ID where there is one and not a key.
///
/// In params, a subject with an ID and keys together, with neither, with an
/// empty key, or with a field or a `type` it does not have is refused as
/// `invalid`. "Subjects" in docs/internals/contract.md says what every read
/// does with a subject, and which plays have none.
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

/// How `history.span` buckets plays, and how `seriesBy` buckets a ranked
/// list's. A bucket's label is its `period`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SpanGranularity {
    /// A bucket for each calendar year, labelled `YYYY`.
    Year,
    /// A bucket for each calendar month, labelled `YYYY-MM`.
    Month,
    /// A bucket for each calendar day, labelled `YYYY-MM-DD`. On `history.span`
    /// it needs `scope.fromDate` and `scope.toDate` covering at most
    /// [`MAX_SPAN_DAYS`] (366) days, both ends counted, and is refused as
    /// `invalid` otherwise.
    Day,
    /// A bucket for each hour of each calendar day, labelled `YYYY-MM-DDTHH`,
    /// with the hour `00` to `23` on the play's own local clock. It needs
    /// `scope.fromDate` and `scope.toDate` covering at most
    /// [`MAX_SPAN_DAY_HOUR_DAYS`] (64) days, both ends counted, and is refused
    /// as `invalid` otherwise. On a day the clocks go forward, the hour that is
    /// skipped has no bucket. On a day they go back, both passes of the hour
    /// that repeats are one bucket, whose first and last instants are the true
    /// ones.
    DayHour,
    /// A bucket for each hour of the day, labelled `00` to `23` on the play's
    /// own local clock, with the plays of every day in scope added together.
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
/// The most days, both ends counted, a `history.span` by `day` may cover (the
/// same as [`MAX_SERIES_DAYS`]).
pub const MAX_SPAN_DAYS: u32 = 366;
/// The most days, both ends counted, a span or a series by `day_hour` may
/// cover: at most 64 × 24 = 1,536 buckets.
pub const MAX_SPAN_DAY_HOUR_DAYS: u32 = 64;
/// The most series a layered `history.span` answers with ("Answer size" in
/// docs/internals/contract.md).
pub const MAX_SPAN_SERIES: u32 = 1_000;
/// The most entries all buckets' `layers` on `history.span` hold together.
pub const MAX_SPAN_LAYER_CELLS: u32 = 16_384;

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

/// Asks `history.span` for each bucket's most played artists, albums or songs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct SpanTopParams {
    /// Which kind fills each bucket's `top`. It may be the kind `scope.subject`
    /// is: `artists` under an artist subject gives that artist and the artists
    /// credited with them.
    pub kind: SpanTopKind,
    /// The most entries each bucket gets: 1 to [`MAX_SPAN_TOP`] (5), and
    /// [`DEFAULT_SPAN_TOP`] (3) when left out. `0` or more than 5 is refused as
    /// `invalid`. Every bucket gets fewer where names are so long that the
    /// answer would not fit a message ("Answer size" in
    /// docs/internals/contract.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// How `history.span` splits each bucket into layers. Each value goes with one
/// kind of `scope.subject`, and any other pairing, such as any value with a
/// song subject, is refused as `invalid`. Series that do not fit one answer are
/// left out, and their plays stay in `plays` with no layer ("Answer size" in
/// docs/internals/contract.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SpanLayers {
    /// By the calendar year in which the play's first-credited artist was first
    /// played, over all time and whatever the scope. Valid only with no
    /// `scope.subject`. A play credited to several artists is in its
    /// first-credited artist's layer alone, so a bucket's layers sum to its
    /// `plays`, while each of those artists still takes their own first year
    /// from it.
    ArtistFirstPlayedYear,
    /// By album. Valid only with an artist `scope.subject`. A play with no
    /// album is in `plays` with no layer.
    Albums,
    /// By song. Valid only with an album `scope.subject`. An unbound play with
    /// an empty artist or title key is in `plays` with no layer.
    Songs,
}

/// The params of `history.span`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySpanParams {
    /// The scope. Omit for all music over all time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<HistoryScope>,
    /// How to bucket the plays. `day` and `day_hour` need both of the scope's
    /// dates, within the bound each names ([`SpanGranularity`]).
    pub by: SpanGranularity,
    /// Give each bucket its most played artists, albums or songs. Omit for
    /// none. With `by` of `day`, `month` or `day_hour` it needs
    /// `scope.fromDate` and `scope.toDate` covering at most
    /// [`MAX_SPAN_TOP_BUCKETS`] (64) buckets: 64 days, 64 months, or 2 days of
    /// hours. The bound is on the dates asked for, whatever plays there are,
    /// and a request outside it is refused as `invalid`. `year` and `hour` need
    /// no dates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<SpanTopParams>,
    /// Split each bucket into layers ([`SpanLayers`]). Omit for totals alone:
    /// `series` and every bucket's `layers` are then empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<SpanLayers>,
}

/// One top subject inside a [`SpanBucket`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SpanTopItem {
    /// The artist, album or song, as a subject that History reads take.
    pub subject: HistorySubject,
    /// Display name of the artist, album, or song.
    pub name: String,
    /// Display artist name for albums and songs. Omitted for artists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_name: Option<String>,
    /// The artist of an album or a song, as a subject that History reads take.
    /// Left out for an artist, where no artist is known, and for an album whose
    /// credited artist has no counted play on it ("Subjects" in
    /// docs/internals/contract.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// A picture: an artist's portrait or a cover standing in for one, an
    /// album's cover, or the cover of one of a song's albums ("Pictures and
    /// colours" in docs/internals/contract.md). Left out when the hub has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// For an artist with an `imageId`, whether it is a portrait and not a
    /// cover standing in for one. Left out for albums and songs, and when there
    /// is no `imageId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub portrait: Option<bool>,
    /// The colour stored for `imageId`. Left out when none is stored or the
    /// picture is close to grey.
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
    /// The album or song, as a subject that History reads take. Left out for a
    /// cohort of `artist_first_played_year`.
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
    /// The cover of the album or song ("Pictures and colours" in
    /// docs/internals/contract.md). Left out when the hub has none, and for a
    /// cohort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// The colour stored for `imageId`. Left out when none is stored or the
    /// picture is close to grey.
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
    /// Distinct local listening dates (`YYYY-MM-DD`) in this bucket, which is 1
    /// for a bucket by `day` or `day_hour`.
    pub days: u64,
    /// The instant, in Unix milliseconds, of the earliest counted, dated play
    /// in this bucket and in scope. Every bucket the server gives has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub first_played_at_ms: Option<i64>,
    /// The UTC offset, in minutes, of that earliest play in the zone it was
    /// recorded in, as [`Play::utc_offset_minutes`] gives it, so that a client
    /// shows the time as it was where the play was heard. Ingest and derivation
    /// store a play's local date and its offset together, so every bucket has
    /// one, but for a dated play stored some other way with no offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub first_utc_offset_minutes: Option<i32>,
    /// The instant, in Unix milliseconds, of the latest counted, dated play in
    /// this bucket and in scope. Every bucket the server gives has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_played_at_ms: Option<i64>,
    /// The UTC offset, in minutes, of that latest play, as
    /// `firstUtcOffsetMinutes` is of the earliest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_utc_offset_minutes: Option<i32>,
    /// This bucket's plays by series, each entry pointing into
    /// [`HistorySpan::series`]. Empty when `layers` was not asked for. Plays
    /// that have no layer are in `plays` alone ([`SpanLayers`]).
    pub layers: Vec<SpanLayerPlays>,
    /// This bucket's most played of the kind `top` asked for: up to `top.limit`
    /// entries, most plays first and then in the order "Tie order" in
    /// docs/internals/contract.md gives. Left out when `top` was not asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub top: Option<Vec<SpanTopItem>>,
}

/// What `scope.subject` is, on `HistorySpan.about`: its name, what it belongs
/// to and its picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SubjectSummary {
    /// The subject as resolved, following merges and links to the library, as a
    /// subject that History reads take. There for every artist, album and song.
    /// It is optional so that a description of something that is not music can
    /// leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub subject: Option<HistorySubject>,
    /// Its name: the library's when it is in the library, and otherwise the
    /// spelling played most.
    pub name: String,
    /// Display artist name for albums and songs. Omitted for artists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_name: Option<String>,
    /// The artist of an album or a song, as a subject that History reads take.
    /// Left out for an artist, where no artist is known, and for an album whose
    /// credited artist has no counted play on it ("Subjects" in
    /// docs/internals/contract.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// For a song, the name of its main album: the one it was played from most
    /// over all time, or else, for a song in the library, the earliest release
    /// that lists it. Left out for artists and albums, and for a song with no
    /// known album.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album_name: Option<String>,
    /// That album, as a subject that History reads take. There whenever
    /// `albumName` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album_subject: Option<HistorySubject>,
    /// A picture: an artist's portrait or a cover standing in for one, an
    /// album's cover, or the cover of one of a song's albums ("Pictures and
    /// colours" in docs/internals/contract.md). Left out when the hub has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// For an artist with an `imageId`, whether it is a portrait and not a
    /// cover standing in for one. Left out for albums and songs, and when there
    /// is no `imageId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub portrait: Option<bool>,
    /// The colour stored for `imageId`. Left out when none is stored or the
    /// picture is close to grey.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
}

/// The result of `history.span`.
///
/// `buckets` holds only the periods that have plays. To draw every month of the
/// whole history, a client lays out each calendar month from the first bucket's
/// (`buckets[0].period`) through the later of the server's current month (the
/// first seven characters of `todayDate`) and the last bucket's, and draws a
/// month with no bucket as zero plays. With no buckets there is no dated
/// history to draw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySpan {
    /// What `scope.subject` is. There whenever a subject was given and
    /// resolves, even with no plays in scope. Left out with no subject, and for
    /// a key subject that names nothing heard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<SubjectSummary>,
    /// The server's local date now, as `YYYY-MM-DD`, so that a client can lay
    /// out a calendar up to today without another call.
    pub today_date: String,
    /// The counted plays in scope. With no date bound and no `timeOfWeek`, they
    /// include the `undated` ones.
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
    /// The nearest local date before `scope.fromDate`, as `YYYY-MM-DD`, that
    /// has a counted, dated play under the same `scope.subject` and
    /// `scope.timeOfWeek`, so a client that steps to it finds plays. It is
    /// worked out only when the request gives both `scope.fromDate` and
    /// `scope.toDate`, and is then left out only when there is no such date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_date: Option<String>,
    /// The nearest local date after `scope.toDate`, as `YYYY-MM-DD`, that has a
    /// counted, dated play under the same `scope.subject` and
    /// `scope.timeOfWeek`. It is worked out only when the request gives both
    /// `scope.fromDate` and `scope.toDate`, and is then left out only when
    /// there is no such date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_date: Option<String>,
    /// The counted plays in scope that are not dated: those with no instant,
    /// with no zone, or stamped after now. Zero when the scope has a date bound
    /// or a `timeOfWeek`.
    pub undated: u64,
    /// The buckets that have plays, in ascending order of `period`.
    pub buckets: Vec<SpanBucket>,
    /// The series that every bucket's `layers` point into, when `layers` was
    /// asked for: albums or songs with the most plays first, or cohorts with
    /// the oldest year first. Empty otherwise.
    pub series: Vec<SpanSeries>,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// One album a song was heard from, in a [`HeardSong`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SongAlbum {
    /// The album, as a subject that History reads take.
    pub subject: HistorySubject,
    /// The album's credited artist, as a subject that History reads take. There
    /// only when that artist has a counted play on this album, so a compilation
    /// has none ("Subjects" in docs/internals/contract.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// The name of the album's credited artist. There even where
    /// `artistSubject` is not, and left out only when no name is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_name: Option<String>,
    /// The album's display title.
    pub name: String,
    /// The album's cover ("Pictures and colours" in
    /// docs/internals/contract.md). Left out when the hub has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// The colour stored for `imageId`. Left out when none is stored or the
    /// picture is close to grey.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// Counted plays of this song from this album in scope.
    pub plays: u64,
}

/// One song heard. A bound play is of its recording, and an unbound play is of
/// the song that its artist key and title key name together. An unbound play
/// with an empty artist or title key is of no song and is left out ("Subjects"
/// in docs/internals/contract.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HeardSong {
    /// The song, as a subject that History reads take.
    pub subject: HistorySubject,
    /// The song's first-credited artist, as a subject that History reads take,
    /// when one is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// Its title: the library's, or the spelling played most.
    pub title: String,
    /// Display artist name.
    pub artist_name: String,
    /// The cover of one of the song's albums ("Pictures and colours" in
    /// docs/internals/contract.md). Left out when the hub has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// The colour stored for `imageId`. Left out when none is stored or the
    /// picture is close to grey.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// The albums the song was heard from in scope, most plays first and then
    /// in the order "Tie order" in docs/internals/contract.md gives. At most
    /// [`MAX_SONG_ALBUMS`] (10).
    pub albums: Vec<SongAlbum>,
    /// How many albums the song was heard from in scope. There only when that
    /// is more than [`MAX_SONG_ALBUMS`] (10), so that `albums` leaves some out.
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
    /// This page of them. It can hold fewer than `limit` while there are more
    /// ("Answer size" in docs/internals/contract.md).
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

/// How many plays on each side of a play of the subject `history.sessions`
/// gives with it. Windows that touch or overlap are joined.
pub const SESSION_MATCH_CONTEXT: u32 = 2;

/// Maximum plays returned for any single session in `history.sessions`.
pub const MAX_SESSION_PLAYS: u32 = 200;

/// The most plays one answer of `history.recent`, `history.plays`,
/// `history.sessions`, or `history.session` holds.
pub const MAX_PLAYS: u32 = 500;

/// How many plays the server walks from a play, each way, to find where its
/// listening session starts or ends.
///
/// A session of at most one more than this (4,097 plays) is exact in every
/// read. In a longer one, a field that needs an end the walk did not reach is
/// left out ("Long sessions" in docs/internals/contract.md).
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
    /// Whether this play begins a listening session: it began 30 minutes or
    /// more after the play before it ended. Midnight begins none. Always exact.
    pub session_start: bool,
    /// The play that began this play's session, which is this play when
    /// `sessionStart` is `true`. It is the same on every page and in every
    /// read. Left out when that play is more than [`MAX_SESSION_WALK`] plays
    /// earlier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub session_start_play_id: Option<PlayId>,
    /// Whether this is the listener's earliest counted, dated play of its song,
    /// over all time and whatever the request's scope. `false` for a play that
    /// does not count or is not dated, for an unbound play with no
    /// `songSubject`, and when an earlier play of the song with no known date
    /// may exist.
    pub first_song_play: bool,
    /// Whether this is the listener's earliest counted, dated play on which its
    /// first-credited artist is credited first, over all time and whatever the
    /// request's scope. An earlier play that credits the artist in another
    /// place neither takes the mark nor withholds it. `false` for a play that
    /// does not count or is not dated, and when an earlier play of the artist
    /// with no known date may exist.
    pub first_artist_play: bool,
}

/// The params of `history.plays`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryPlaysParams {
    /// Give the page centred on this play. Not with `scope.fromDate`,
    /// `scope.toDate`, `before` or `after`. `scope.subject` and
    /// `scope.timeOfWeek` narrow the plays around it, and a play that does not
    /// exist or that they leave out is `not_found`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub around_play_id: Option<PlayId>,
    /// The scope. Omit for every play.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<HistoryScope>,
    /// Give the plays just older than this cursor, which is another page's
    /// `older`. Not with `after` or `aroundPlayId`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_cursor_opt"
    )]
    pub before: Option<PlayCursor>,
    /// Give the plays just newer than this cursor, which is another page's
    /// `newer`. Not with `before` or `aroundPlayId`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_cursor_opt"
    )]
    pub after: Option<PlayCursor>,
    /// How many plays: 1 to [`MAX_PLAYS`] (500), and 50 when left out. `0` or
    /// more than 500 is refused as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The result of `history.plays`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryPlays {
    /// The plays, oldest first. It can hold fewer than `limit` while there are
    /// more ("Answer size" in docs/internals/contract.md).
    pub plays: Vec<HistoryPlay>,
    /// The cursor to give as `before` for older plays. Left out when there are
    /// none in scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older: Option<PlayCursor>,
    /// The cursor to give as `after` for newer plays. Left out when there are
    /// none in scope.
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
    /// Where this play is in its session, counting from zero. It is for
    /// information: a client draws a collapsed session from the counts of plays
    /// left out ("Gaps" in docs/internals/contract.md). Left out when the
    /// session's start is more than [`MAX_SESSION_WALK`] plays earlier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub position: Option<u64>,
    /// In `history.sessions`, how many plays of the session were left out
    /// between the play returned before this one and this one. Left out when
    /// none were, and always on a session's first play, whose count is
    /// `HistorySession.omittedBefore`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub omitted_before: Option<u64>,
    /// Whether this play is of the subject the request gave. Left out when it
    /// gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub matched: Option<bool>,
}

/// One listening session in `history.sessions`: a header and some of the
/// session's plays.
///
/// "Sessions" in docs/internals/contract.md says which plays those are and how
/// a client draws them. A field that needs an end of the session more than
/// [`MAX_SESSION_WALK`] plays away is left out and never guessed ("Long
/// sessions" in docs/internals/contract.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySession {
    /// The play that began this session. Left out when the session's start was
    /// not reached, as `omittedBefore` then is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_start_play_id: Option<PlayId>,
    /// How many plays the whole session has, counted or not and returned or
    /// not. Left out when either end of the session was not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<u64>,
    /// How many plays of `scope.subject` the whole session has, whatever the
    /// scope's dates and `timeOfWeek`. Left out when the request gave no
    /// subject, and when either end of the session was not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_count: Option<u64>,
    /// When the session's first play began. Left out for a session of one play
    /// with no instant, and when the session's start was not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    /// The local date of the session's first play, as `YYYY-MM-DD`: the day a
    /// client files the session under, whether or not that play is among those
    /// returned. Left out when the session's start was not reached or that play
    /// has no local date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_date: Option<String>,
    /// The UTC offset, in minutes, of the session's first play in its own zone,
    /// as [`Play::utc_offset_minutes`] gives it, for showing `startedAtMs` as
    /// it was there. Left out when the session's start was not reached or that
    /// play has no zone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_utc_offset_minutes: Option<i32>,
    /// When the session's last play ended, as the session rule reckons it:
    /// `playedAtMs` and `playedMs`, or else `playedAtMs` and `durationMs`, or
    /// else `playedAtMs` alone. Left out for a session of one play with no
    /// instant, and when the session's end was not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    /// How many plays of the session come before the first one returned. There
    /// whenever it is known, and `0` says none. Left out when the session's
    /// start was not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_before: Option<u64>,
    /// How many plays of the session come after the last one returned. There
    /// whenever it is known, and `0` says none. Left out when the session's end
    /// was not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_after: Option<u64>,
    /// The plays returned, oldest first.
    pub plays: Vec<HistorySessionPlay>,
}

/// The params of `history.sessions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySessionsParams {
    /// The scope. Omit for all music over all dates. With `subject`, the answer
    /// is the sessions that hold a play of it; without, every session.
    /// `fromDate` and `toDate` choose where the first page lands, so they
    /// cannot be given with `before`, `after` or `aroundPlayId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<HistoryScope>,
    /// Give the page centred on the session that holds this play. Not with
    /// `scope.fromDate`, `scope.toDate`, `before` or `after`. The scope chooses
    /// sessions and not plays, so the play itself may be one that
    /// `scope.subject` or `scope.timeOfWeek` leaves out. One that does not exist,
    /// or whose session holds no play in scope, is `not_found`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub around_play_id: Option<PlayId>,
    /// Give the sessions just older than this cursor, which is another page's
    /// `older`. Not with `after`, `aroundPlayId`, `scope.fromDate` or
    /// `scope.toDate`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_cursor_opt"
    )]
    pub before: Option<PlayCursor>,
    /// Give the sessions just newer than this cursor, which is another page's
    /// `newer`. Not with `before`, `aroundPlayId`, `scope.fromDate` or
    /// `scope.toDate`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_cursor_opt"
    )]
    pub after: Option<PlayCursor>,
    /// How many sessions: 1 to [`MAX_SESSIONS`] (50), and [`DEFAULT_SESSIONS`]
    /// (20) when left out. `0` or more than 50 is refused as `invalid`. An
    /// answer also stops, between sessions, at [`MAX_PLAYS`] (500) plays, and
    /// always holds at least one session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The result of `history.sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySessions {
    /// The sessions, oldest first. It can hold fewer than `limit` while there
    /// are more ("Answer size" in docs/internals/contract.md).
    pub sessions: Vec<HistorySession>,
    /// The cursor to give as `before`, with the same `subject` and `timeOfWeek`
    /// and no dates, for older sessions. Left out when there are none on any
    /// date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older: Option<PlayCursor>,
    /// The cursor to give as `after`, with the same `subject` and `timeOfWeek`
    /// and no dates, for newer sessions. Left out when there are none on any
    /// date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer: Option<PlayCursor>,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// The params of `history.session`.
///
/// A request names its place in exactly one of three ways. `playId` opens the
/// session that holds that play. `beforePlayId` or `afterPlayId` gives the
/// plays just before or just after a play, which may be any play of the
/// session, so a client can fill a gap from a play it already shows. Giving
/// `playId` with either of the others, giving both of the others, or giving
/// none is refused as `invalid`. "Opening one session" in
/// docs/internals/contract.md says what each page holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySessionParams {
    /// Any play of the session to open, such as `session.sessionStartPlayId ??
    /// session.plays[0].playId`. Not with `beforePlayId`, `afterPlayId` or
    /// `untilPlayId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_id: Option<PlayId>,
    /// A subject whose plays are marked `matched`, as in `history.sessions`. It
    /// narrows nothing. Omit for no `matched` and no `matchedCount`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_history_subject_opt"
    )]
    pub subject: Option<HistorySubject>,
    /// Give up to `limit` plays just before this play in its session, and not
    /// the play itself. It may be any play of the session, or another page's
    /// `olderPlayId`. Not with `playId` or `afterPlayId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_play_id: Option<PlayId>,
    /// Give up to `limit` plays just after this play in its session, and not
    /// the play itself. It may be any play of the session, or another page's
    /// `newerPlayId`. Not with `playId` or `beforePlayId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_play_id: Option<PlayId>,
    /// Stop before reaching this play, which is on the far side of a gap being
    /// filled. It needs `beforePlayId` or `afterPlayId`, and must lie strictly
    /// beyond it: after `afterPlayId`, or before `beforePlayId`. Neither play
    /// may be one with no instant. The page still ends at the session's end
    /// when this play is in another session. Omit to read to the session's end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_play_id: Option<PlayId>,
    /// How many plays: 1 to [`MAX_PLAYS`] (500), which is also the default. `0`
    /// or more than 500 is refused as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The result of `history.session`: one page of a session's plays, with what is
/// known of the whole session.
///
/// A field that needs an end of the session more than [`MAX_SESSION_WALK`]
/// plays away is left out and never guessed ("Long sessions" in
/// docs/internals/contract.md). A page can hold fewer plays than `limit` while
/// there are more ("Answer size" in docs/internals/contract.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistorySessionPage {
    /// The play that began this session. Left out when it is more than
    /// [`MAX_SESSION_WALK`] plays away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_start_play_id: Option<PlayId>,
    /// How many plays the whole session has. There only on the page that opens
    /// a session (`playId`), and only when both of the session's ends were
    /// reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<u64>,
    /// How many plays of `subject` the whole session has. There only on the
    /// page that opens a session (`playId`), when a `subject` was given and
    /// both of the session's ends were reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_count: Option<u64>,
    /// When the session's first play began. Left out for a session of one play
    /// with no instant, and when the session's start was not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    /// The local date of the session's first play, as `YYYY-MM-DD`. Left out
    /// when the session's start was not reached or that play has no local date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_date: Option<String>,
    /// The UTC offset, in minutes, of the session's first play in its own zone.
    /// Left out when the session's start was not reached or that play has no
    /// zone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_utc_offset_minutes: Option<i32>,
    /// When the session's last play ended. Left out for a session of one play
    /// with no instant, on a `beforePlayId` page, on an `afterPlayId` page that
    /// stopped at `untilPlayId`, and when the session's end was not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    /// How many plays are still to read before the first one on this page: to
    /// the session's start, or to `untilPlayId` on a `beforePlayId` page that
    /// gave one. There whenever it is known, and `0` says none. Left out when
    /// that point is more than [`MAX_SESSION_WALK`] plays away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_before: Option<u64>,
    /// How many plays are still to read after the last one on this page: to the
    /// session's end, or to `untilPlayId` on an `afterPlayId` page that gave
    /// one. There whenever it is known, and `0` says none. Left out when that
    /// point is more than [`MAX_SESSION_WALK`] plays away, and on a
    /// `beforePlayId` page with no `untilPlayId`, which does not walk forward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_after: Option<u64>,
    /// The plays on this page, oldest first.
    pub plays: Vec<HistorySessionPlay>,
    /// The play to give as `beforePlayId`, with the same `untilPlayId` if one
    /// was given, for the plays before these. Left out when none are left to
    /// read on that side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_play_id: Option<PlayId>,
    /// The play to give as `afterPlayId`, with the same `untilPlayId` if one
    /// was given, for the plays after these. Left out when none are left to
    /// read on that side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer_play_id: Option<PlayId>,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// Which side of the scope's song `history.neighbors` looks on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum NeighborDirection {
    /// The songs played next after it.
    Next,
    /// The songs played just before it.
    Previous,
}

/// How `history.neighbors` orders the songs it lists. Songs of equal rank come
/// in the order "Tie order" in docs/internals/contract.md gives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum NeighborOrder {
    /// Most transitions first. The default.
    #[default]
    Transitions,
    /// Most distinct local dates, among the plays of the scope's song that had
    /// a transition, first.
    Days,
    /// Earliest first transition date first.
    First,
    /// Latest last transition date first.
    Last,
}

/// The params of `history.neighbors`: which songs were played next after one
/// song, or just before it.
///
/// For each counted, dated play of the scope's song in scope, the neighbour is
/// the nearest counted play after it (`next`) or before it (`previous`) in the
/// same listening session. A play that does not count is passed over, though it
/// still decides where the session ends. Each pairing of a play with its
/// neighbour is one transition. A song is never its own neighbour: where the
/// nearest counted play is of the same song, which a recording merged into this
/// one is, that play has no neighbour and the read looks no further.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct HistoryNeighborsParams {
    /// The scope. Its `subject` is required and must be a song, and anything
    /// else is refused as `invalid`.
    pub scope: HistoryScope,
    /// Whether to list the songs played next or the songs played before.
    pub direction: NeighborDirection,
    /// The order. Most transitions (`transitions`) first when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<NeighborOrder>,
    /// How many songs: 1 to [`MAX_SONGS`] (500), and [`DEFAULT_HEARD`] (100)
    /// when left out. `0` or more than 500 is refused as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// How many to pass over first, and `0` when left out. For the next page,
    /// add the number of rows received, which can be fewer than `limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
}

/// One song played next after the scope's song, or just before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NeighborSong {
    /// The song, as a subject that History reads take.
    pub subject: HistorySubject,
    /// The song's artist, as a subject that History reads take, when one is
    /// known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist_subject: Option<HistorySubject>,
    /// Song title: canonical library title, or spelling played most.
    pub title: String,
    /// Display artist name.
    pub artist_name: String,
    /// The cover of the album this song was most often a neighbour from, among
    /// those that have a cover, or else its recording's cover in the library
    /// ("Pictures and colours" in docs/internals/contract.md). Left out when
    /// the hub has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// The colour stored for `imageId`. Left out when none is stored or the
    /// picture is close to grey.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dominant_color: Option<DominantColor>,
    /// How many times, in scope, this song was the neighbour of a play of the
    /// scope's song. A row has no `plays`, so that a count of plays and a count
    /// of transitions never share a name.
    pub transitions: u64,
    /// On how many distinct local dates the plays of the scope's song that had
    /// this neighbour were.
    pub days: u64,
    /// The earliest local date, as `YYYY-MM-DD`, of a play of the scope's song
    /// that had this neighbour. The date is that play's and not the
    /// neighbour's, so a session that runs past midnight stays within the
    /// scope's dates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub first_transition_date: Option<String>,
    /// The latest local date, as `YYYY-MM-DD`, of a play of the scope's song
    /// that had this neighbour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_transition_date: Option<String>,
    /// All this song's own counted plays, dated or not, whatever the scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub lifetime_plays: Option<u64>,
    /// The local date of the first of all this song's own dated plays, as
    /// `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub lifetime_first_played_date: Option<String>,
    /// The local date of the last of all this song's own dated plays, as
    /// `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub lifetime_last_played_date: Option<String>,
}

/// The result of `history.neighbors`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NeighborSongs {
    /// This page of them. It can hold fewer than `limit` while there are more
    /// ("Answer size" in docs/internals/contract.md).
    pub songs: Vec<NeighborSong>,
    /// How many songs there are in all.
    pub total: u64,
    /// The library revision this was read at.
    pub library_revision: u64,
}

/// Default number of matches per kind returned by `history.search`.
pub const DEFAULT_HISTORY_SEARCH: u32 = 5;

/// Maximum number of matches per kind returned by `history.search`.
pub const MAX_HISTORY_SEARCH: u32 = 20;

/// The params of `history.search`: finds the artists, albums and songs heard in
/// a scope by a text.
///
/// The text and every name are compared as History's normalised keys, which
/// ignore case, accents and most punctuation ("Search" in
/// docs/internals/history.md). A text matches an artist when each of its words
/// begins a word of the artist's name or key. It matches an album or a song
/// when each of its words begins a word of the title or of the artist's name. A
/// name in a script written without spaces is one word, so it matches only from
/// its start. An artist merged into another is found by the name of the artist
/// it was merged into, and an album or a song is found by that name and by the
/// artist's name as it was credited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistorySearchParams {
    /// The text. One with no word left after normalising, such as an empty one,
    /// finds nothing: the lists are empty and the totals zero.
    pub query: String,
    /// The dates and `timeOfWeek` to search in: only music with a counted play
    /// there is found, and `plays` counts there. Omit for all time. A `subject`
    /// is refused as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub scope: Option<HistoryScope>,
    /// How many of each kind: 1 to [`MAX_HISTORY_SEARCH`] (20), and
    /// [`DEFAULT_HISTORY_SEARCH`] (5) when left out. `0` or more than 20 is
    /// refused as `invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<u32>,
}

/// How many of each kind `history.search` found, however many it lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HistorySearchTotals {
    /// The artists found.
    pub artists: u64,
    /// The albums found.
    pub albums: u64,
    /// The songs found.
    pub songs: u64,
}

/// The result of `history.search`: the artists, albums and songs that match the
/// text and have a counted play in scope.
///
/// Each list comes in one order. First are those whose whole name is the text,
/// which for an album or a song is its whole title, and then the rest. Within
/// each, the most plays in scope come first, and then the order "Tie order" in
/// docs/internals/contract.md gives. Music that has no subject is not found
/// ("Subjects" in docs/internals/contract.md). A list can stop short of `limit`
/// so that the answer fits one message ("Answer size" in
/// docs/internals/contract.md), and `totals` says how many matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HistorySearchResults {
    /// The artists found.
    pub artists: Vec<HeardArtist>,
    /// The albums found.
    pub albums: Vec<HeardAlbum>,
    /// The songs found.
    pub songs: Vec<HeardSong>,
    /// How many of each kind matched, however many the lists hold.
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

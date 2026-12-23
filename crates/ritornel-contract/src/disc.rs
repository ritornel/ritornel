//! CD drives, the discs in them and ripping: the `discs.*` calls.

use serde::{Deserialize, Serialize};

use crate::CommandId;
#[cfg(test)]
use crate::corrections::MUSICBRAINZ_ID;

open_enum! {
    /// How a drive stands.
    pub enum DiscDriveState {
        /// No disc is in it.
        Empty = "empty",
        /// What the disc is, is being looked up.
        Identifying = "identifying",
        /// Its disc can be ripped.
        Ready = "ready",
        /// Its disc is being ripped.
        Ripping = "ripping",
        /// The rip is being written and added to the library.
        Adding = "adding",
        /// The rip is in the library.
        Added = "added",
        /// The rip is held, since not every track is certain: `discs.rip`
        /// reads those tracks again, and `discs.keep` adds it as it is. It is
        /// held while the disc is out to be cleaned, until another goes in.
        Held = "held",
        /// The disc cannot be ripped, or the rip failed, and `problem` says
        /// why.
        Failed = "failed",
    }
}

open_enum! {
    /// How a track of a disc stands.
    pub enum DiscTrackState {
        /// Not read yet.
        Waiting = "waiting",
        /// Being read.
        Reading = "reading",
        /// Read, and not yet vouched for.
        Read = "read",
        /// Other people's rips are the same.
        Verified = "verified",
        /// No one else's rip is known, but it reads the same every time.
        Consistent = "consistent",
        /// Damaged, and put right from other people's rips.
        Repaired = "repaired",
        /// Not every sample is certain.
        Uncertain = "uncertain",
    }
}

open_enum! {
    /// What a rip under way is doing.
    pub enum DiscPhase {
        /// Reading the disc, or the tracks that are ripped again.
        Reading = "reading",
        /// Reading again what no one else's rip vouches for.
        ReadingAgain = "readingAgain",
        /// Reading damaged spots until their readings agree.
        Settling = "settling",
        /// Putting damage right from other people's rips.
        Repairing = "repairing",
    }
}

/// The result of `discs.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiscDrives {
    /// Every CD drive of the hub's machine, as last seen.
    pub drives: Vec<DiscDrive>,
    /// Whether the server is looking at them now, so that the next answer can
    /// differ. It looks because it is asked.
    pub looking: bool,
}

/// A CD drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscDrive {
    /// The drive, for as long as the server runs.
    pub drive: String,
    /// What its maker calls it.
    pub name: String,
    /// How it stands.
    #[cfg_attr(test, ts(as = "crate::open::Open<DiscDriveState>"))]
    pub state: DiscDriveState,
    /// Whether it stopped answering during a rip, which goes on once it is
    /// back.
    pub away: bool,
    /// What went wrong, in a sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// Whether a disc is in it. A held rip can be without its disc.
    pub loaded: bool,
    /// The audio CD in it, or the one whose rip is held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<DiscInDrive>,
}

/// An audio CD in a drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscInDrive {
    /// Its MusicBrainz disc ID.
    pub disc_id: String,
    /// The releases it can be, the likeliest first. None if MusicBrainz knows
    /// none, or did not answer.
    pub editions: Vec<DiscEdition>,
    /// The release it is ripped as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    /// Whether the library already has a rip of this disc.
    pub in_library: bool,
    /// How many other people's rips of it AccurateRip or CTDB knows, whichever
    /// is more.
    pub known_rips: u32,
    /// Whether `discs.cover` has a picture of it.
    pub has_cover: bool,
    /// Its tracks, in order.
    pub tracks: Vec<DiscTrack>,
    /// What the rip is doing, while it is under way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<crate::open::Open<DiscPhase>>"))]
    pub phase: Option<DiscPhase>,
    /// How long the rip still takes, once that can be told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_duration_ms: Option<u64>,
}

/// A release a disc can be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscEdition {
    /// Its MusicBrainz release ID.
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_id: String,
    /// The album's title.
    pub title: String,
    /// The album's artist, as printed.
    pub artist: String,
    /// When it came out, as far as is known: a year, a month or a day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Where it came out, as a country code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// Its barcode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
    /// The title of each track.
    pub titles: Vec<String>,
}

/// A track of a disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiscTrack {
    /// Its number on the disc.
    pub number: u32,
    /// How long it is.
    pub duration_ms: u64,
    /// How much of its reading is done, as a share of its length. A track that
    /// no one else has ripped is read twice.
    pub read_duration_ms: u64,
    /// How it stands.
    #[cfg_attr(test, ts(as = "crate::open::Open<DiscTrackState>"))]
    pub state: DiscTrackState,
    /// How many rips in AccurateRip are the same.
    pub accurate_rip: u32,
    /// How many rips in CTDB are the same.
    pub ctdb: u32,
    /// How much of it is not certain, or was put right.
    pub damaged_duration_ms: u64,
}

/// The params of `discs.cover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscCoverParams {
    /// The drive.
    pub drive: String,
}

/// The result of `discs.cover`: the front of the disc's album, as a small JPEG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiscCover {
    /// The disc it is of, by its MusicBrainz disc ID.
    pub disc_id: String,
    /// Its bytes, in hexadecimal.
    pub hex: String,
}

/// The params of `discs.rip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscRipParams {
    /// The command.
    pub command_id: CommandId,
    /// The drive.
    pub drive: String,
    /// The disc that was shown, by its MusicBrainz disc ID. Another in the
    /// drive is refused.
    pub disc_id: String,
    /// The release it is ripped as, one of `editions`. Left out, the likeliest,
    /// which the barcode on the disc can still decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub edition: Option<String>,
}

/// The params of a command about one drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscCommandParams {
    /// The command.
    pub command_id: CommandId,
    /// The drive.
    pub drive: String,
}

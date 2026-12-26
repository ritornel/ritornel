//! How far the hub's online lookups are, and what is in their way:
//! `lookups.status`. See "Lookups status" in docs/internals/contract.md.

use serde::{Deserialize, Serialize};

use crate::{CreditState, IdentificationOutcome, OptionalSetting, Setting};

open_enum! {
    /// Whether the hub has a token that a service answers by.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum LookupToken {
        /// The listener has given none, so the service is not asked.
        None = "none",
        /// There is one. Whether it is used is said by the service's switch.
        Set = "set",
        /// One was given that cannot be used, such as a file that other users
        /// can read. The server's log says why.
        Unusable = "unusable",
        /// The service refused it, and is not asked again before the server
        /// restarts.
        Refused = "refused",
    }
}

open_enum! {
    /// What a stage of the lookups does now.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum LookupState {
        /// It asks nothing in this run, as the settings have it.
        Off = "off",
        /// Nothing is left that the hub asks by itself, or the stage has yet to
        /// look at the library.
        Idle = "idle",
        /// It asks now, or its job is queued.
        Running = "running",
        /// It asks nothing now, and goes on by itself at `nextAtMs`.
        Waiting = "waiting",
    }
}

/// Until when a service is left alone after an outage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LookupRest {
    /// When it may be asked again, as Unix milliseconds.
    pub ends_at_ms: u64,
}

/// A service that the hub asks, as this run has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct LookupService {
    /// What it goes by, such as `musicbrainz` or `discogs`. It never changes.
    pub key: String,
    /// Its name, as in "Data provided by Discogs".
    pub name: String,
    /// Its own switch. It is asked only while `enabled` is on as well.
    pub on: Setting<bool>,
    /// Whether there is a token for it. Left out for a service that takes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<crate::open::Open<LookupToken>>"))]
    pub token: Option<LookupToken>,
    /// The least time between the starts of two requests to it, in
    /// milliseconds.
    pub pace_ms: u64,
    /// The address it is asked at. Its value is hidden from a caller without
    /// `folders:manage`, and so from every client of a satellite.
    pub url: OptionalSetting,
    /// There while credits and artwork leave it alone, as it gave no usable
    /// answer to several requests in a row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resting: Option<LookupRest>,
}

/// What a stage does now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct LookupActivity {
    /// The word for it.
    #[cfg_attr(test, ts(as = "crate::open::Open<LookupState>"))]
    pub state: LookupState,
    /// While it is `waiting`: when it asks again by itself, as Unix
    /// milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at_ms: Option<u64>,
}

/// How many releases have one kind of decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DecisionCount {
    /// The outcome, as `identification.list` gives it on each row. It is never
    /// `pending`: those are `undecided`.
    #[cfg_attr(test, ts(as = "crate::open::Open<IdentificationOutcome>"))]
    pub outcome: IdentificationOutcome,
    /// How the album was looked up, as on the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Why it is not attached, as on the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// How many releases have it.
    pub count: u32,
}

/// Finding out which album at a service each release of the library is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct IdentificationStage {
    /// The releases of the library: `undecided` and every count of `decisions`
    /// together.
    pub releases: u32,
    /// Those that nothing is decided about.
    pub undecided: u32,
    /// The others, by what was decided.
    pub decisions: Vec<DecisionCount>,
    /// The releases that the hub is still to look up, or to look up again. An
    /// undecided one that has nothing to be looked up by is not among them, and
    /// a decided one may be. 0 while the stage is `off`, and left out until it
    /// has looked at the library for the first time in this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outstanding: Option<u32>,
    /// What it does now.
    pub activity: LookupActivity,
}

/// How many albums a service is this far with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreditStateCount {
    /// How far, as `albums.credits` gives it for one album.
    #[cfg_attr(test, ts(as = "crate::open::Open<CreditState>"))]
    pub state: CreditState,
    /// How many albums.
    pub count: u32,
}

/// How far one service is with the credits of all matched albums.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreditsProgress {
    /// The service, by the `key` of its [`LookupService`].
    pub key: String,
    /// The albums by how far it is with each. The counts add up to `albums`,
    /// and a state that no album has is left out.
    pub states: Vec<CreditStateCount>,
    /// The albums that it is still to be asked about, or asked about again. One
    /// that is `fetched` may be among them. One that it can never be asked
    /// about, as nothing leads to it there, is not.
    pub outstanding: u32,
}

/// Fetching who made each album that is matched to one at a service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreditsStage {
    /// The matched albums. Several releases of the library that are matched to
    /// the same one count once.
    pub albums: u32,
    /// Each service of this build, in the order they are asked.
    pub services: Vec<CreditsProgress>,
    /// What it does now.
    pub activity: LookupActivity,
}

open_enum! {
    /// What a picture is of.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum ArtworkKind {
        /// The cover of an album.
        Cover = "cover",
        /// The portrait of an artist.
        Portrait = "portrait",
        /// The wide picture across an artist's page.
        Header = "header",
    }
}

open_enum! {
    /// How far the search for a picture is.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    #[derive(PartialOrd, Ord)]
    pub enum ArtworkState {
        /// One was downloaded and shows. A better one may still be looked for.
        Fetched = "fetched",
        /// No service has one.
        Absent = "absent",
        /// It is still to be looked for, or to be downloaded.
        Waiting = "waiting",
        /// The service whose turn it is could not say, or is left alone. It is
        /// asked again later, and no other in its place.
        Failed = "failed",
        /// None shows, and none is looked for in this run.
        LookupsOff = "lookups_off",
    }
}

/// How many subjects are this far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ArtworkStateCount {
    /// How far.
    #[cfg_attr(test, ts(as = "crate::open::Open<ArtworkState>"))]
    pub state: ArtworkState,
    /// How many subjects.
    pub count: u32,
}

/// How far the pictures of one kind are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ArtworkKindProgress {
    /// The kind.
    #[cfg_attr(test, ts(as = "crate::open::Open<ArtworkKind>"))]
    pub kind: ArtworkKind,
    /// What one is wanted for. For covers: the albums that have no art of their
    /// own, or only a small cover. For portraits: the artists with a MusicBrainz
    /// ID who have none in a picture folder. For headers: all artists with such an
    /// ID. Those that a listener has chosen for are never among them.
    pub subjects: u32,
    /// They by how far each is. The counts add up to `subjects`, and a state that
    /// none is in is left out.
    pub states: Vec<ArtworkStateCount>,
    /// Those for which a service is still to be asked or a picture to be
    /// downloaded. One that is `fetched` may be among them.
    pub outstanding: u32,
}

/// Finding pictures for what has none of its own. It has no job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ArtworkStage {
    /// Each kind of picture that is looked for.
    pub kinds: Vec<ArtworkKindProgress>,
    /// What it does now. It is `idle` too while all that is left is to ask again,
    /// weeks later, what had nothing.
    pub activity: LookupActivity,
    /// Whether iTunes is asked by an album's artist and title, and not by its
    /// barcode alone. Left out by a build without iTunes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_by_names: Option<Setting<bool>>,
}

/// The result of `lookups.status`. It carries no revision, as much of it is
/// not stored: a client reads it again on the `lookups` event, and whenever it
/// connects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct LookupsStatus {
    /// Whether the hub looks anything up by itself in this run.
    pub enabled: Setting<bool>,
    /// The services that this build has, in the order they are asked.
    pub services: Vec<LookupService>,
    /// Which album each release is.
    pub identification: IdentificationStage,
    /// Who made each album.
    pub credits: CreditsStage,
    /// Pictures for what has none of its own. A server before contract 23 leaves
    /// it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork: Option<ArtworkStage>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn what_is_not_known_is_left_out() {
        let service = json!({
            "key": "musicbrainz", "name": "MusicBrainz",
            "on": {"value": true, "setBy": "default"},
            "paceMs": 1100, "url": {"setBy": "file"},
        });
        let stage = json!({
            "releases": 3, "undecided": 3, "decisions": [], "activity": {"state": "idle"},
        });
        let status = json!({
            "enabled": {"value": true, "setBy": "default"},
            "services": [service],
            "identification": stage,
            "credits": {"albums": 0, "services": [], "activity": {"state": "idle"}},
        });
        let read: LookupsStatus = serde_json::from_value(status.clone()).unwrap();
        assert_eq!(read.identification.outstanding, None);
        // Nor of artwork, by a hub of contract 22.
        assert_eq!(read.artwork, None);
        assert_eq!(serde_json::to_value(read).unwrap(), status);
    }
}

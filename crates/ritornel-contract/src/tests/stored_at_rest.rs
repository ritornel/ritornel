//! The contract types whose JSON is kept at rest, in a database or in a
//! file in the data directory, held to the shape they are kept in.
//!
//! A server reads back what it wrote before, so changing one of these
//! types changes what is already on disk. The test below digests their
//! schemas, both as a server reads them and as it writes them, with every
//! type they are made of, and fails when the digest moves. Before writing
//! the new digest, decide how storage follows: a migration, a new version
//! of what is kept, or why nothing kept is affected.
//!
//! This is no exception to a wire rule. It holds a type to its shape
//! whatever the wire rules say of it.

use schemars::Schema;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    FROM_SERVER, STRICT_WITHIN_PARAMS, Sides, TO_SERVER, deny_unknown_on_to_server, in_name_order,
};
use crate::local::{PreparingJson, ServerJson};
use crate::transcode::Mp3;
use crate::{
    Answered, AnsweredCandidate, AutoTrigger, Awake, BackupReason, CommandId, DeviceChoice,
    DeviceFormat, DeviceHow, DeviceLogClock, DeviceLogging, DeviceLossyTarget,
    DiscEffectiveOptions, DiscManualMetadata, DiscProfileSet, DiscTrackDetail, Format,
    HandoffResult, HistoryRebuilt, ImagesImported, ImportReport, JobState, LibraryCreated,
    LibrarySettingsSet, ListKind, LookupDone, MatchChosen, MatchRefused, MatchUndone, Permission,
    PlaybackChanged, PlaybackMoveParams, Predicate, Query, RatingSet, Receipt, ScanSummary,
    SetRippingSettingsParams, SourceAdded, SpotifyStream, SyncActionErrorCode, SyncActionReason,
    SyncRunErrorCode, SyncStepName, SyncSummary, TokenRole, TranscodeOutcome,
};

/// The digest [`digest`] makes of [`STORED_AT_REST`]. Opening the word
/// lists kept here changed none of their words: a server keeps and reads
/// back only the words it knows, refusing any other where it writes or
/// reads one, so nothing on disk is affected. Closing [`Awake`] and
/// [`DeviceFormat`] within params changed none of their rows either: only
/// `server.setSettings` and `devices.set` read them strictly, and a stored
/// one is still read as the type reads itself. Opening [`TokenRole`] and
/// the `SourceKind` a stored [`SourceAdded`] holds changed no row either:
/// `session.role` takes only a role the server knows, which it checks
/// where it writes and reads one, and a source added is only ever `folder`,
/// which a stored result sent again must still hold to be answered.
/// Contract 19 adds read-only list predicates. Both device validation and
/// `SavedQuery::json` reject them recursively, so no new word reaches a
/// stored rule. Every earlier rule retains its original representation.
/// Adding optional `phase`, `done`, and `total` fields to ephemeral
/// `preparing.json` (`PreparingJson`) keeps `pid` and `step` unchanged so
/// older local readers and writers stay compatible; unknown `phase` words
/// deserialize as `PreparingPhase::Unrecognized`.
/// The answers of the contract-21 decisions about a match are new, so none was
/// kept before in another shape.
/// The disc settings, receipts and rip reports are newly covered here.
/// Their on-disk representations are unchanged.
const EXPECTED_DIGEST: &str = "f0570b380f6e900a9313902a109bd07c50bbb2dc128853c740d7a9fa2b03d4af";

/// Adds a type's schema in both directions, and answers with each.
type Define = fn(&mut Sides) -> (Schema, Schema);

macro_rules! kept {
    ($($kind:ty => $where:literal,)*) => {
        &[$((stringify!($kind), $where, |sides: &mut Sides| (
            sides.to_server.subschema_for::<$kind>(),
            sides.from_server.subschema_for::<$kind>(),
        )),)*]
    };
}

/// Each type kept at rest, by name, and where it is kept.
const STORED_AT_REST: &[(&str, &str, Define)] = kept![
    Answered => "a stored command result",
    AnsweredCandidate => "`curation_decision.record` in library.db, read back as it is",
    AutoTrigger => "`job.params_json` of an automatic scan in server.db",
    Awake => "`server_setting` `link.awake` in server.db",
    BackupReason => "`server_setting` `backup.last` in server.db, and a backup's `backup.json`",
    CommandId => "the key a stored command result is replayed by",
    DeviceChoice => "`sync_action.detail_json` in library.db, as a row's conflict choice",
    DeviceFormat => "`device.format_json` in library.db",
    DeviceHow => "`sync_action.detail_json` in library.db, as how a row's file is made",
    DeviceLogClock => "`device.probe_json` and `sync_run.probe_json` in library.db",
    DeviceLogging => "`device.probe_json` and `sync_run.probe_json` in library.db",
    DeviceLossyTarget => "`device.format_json` in library.db",
    DiscEffectiveOptions => "the effective options in a rip generation's `report.json`",
    DiscManualMetadata => "the frozen rip plan in `manifest.json` and the rip's `report.json`",
    DiscProfileSet => "`command_receipt.result_json` in server.db for `discs.setProfile`",
    DiscTrackDetail => "audio and hidden track results in a rip generation's `report.json`",
    Format => "`sync_action.detail_json` in library.db, as a row's formats",
    HandoffResult => "`command_receipt.result_json` in server.db, for handoff steps",
    HistoryRebuilt => "`library_revision.result_json` in library.db",
    ImagesImported => "a stored command result",
    ImportReport => "`report.json` and `applied.json` of an import run in the data directory",
    JobState => "`job.state` in server.db, as `JobState::as_str` spells it",
    LibraryCreated => "a stored command result",
    LibrarySettingsSet => "a stored command result",
    ListKind => "`sync_rule.query_json` in library.db, as a saved query's list",
    LookupDone => "a stored command result",
    MatchChosen => "a stored command result",
    MatchRefused => "a stored command result",
    MatchUndone => "a stored command result",
    Mp3 => "`device.format_json` in library.db",
    Permission => "`session.permissions_json` in server.db",
    PlaybackChanged => "`command_receipt.result_json` in server.db",
    PlaybackMoveParams =>
        "`command_receipt.pending_move_json` in server.db, as a pending move's movement",
    Predicate => "`sync_rule.query_json` in library.db, as a saved query's filter",
    PreparingJson => "`preparing.json` in the data directory",
    Query => "`sync_rule.query_json` in library.db, as a saved query's query",
    RatingSet => "a stored command result",
    Receipt => "a stored command result",
    ScanSummary => "`job.checkpoint_json` of a scan, and `library_revision` step counts",
    ServerJson => "`server.json` in the data directory",
    SetRippingSettingsParams => "`server_setting` `discs.ripping` in server.db",
    SourceAdded => "a stored command result",
    SpotifyStream => "a staged import run's files in the data directory, and \
        `history_observation.record` in library.db once applied",
    SyncActionErrorCode => "`sync_action.error_code` in library.db",
    SyncActionReason => "`sync_action.reason` in library.db",
    SyncRunErrorCode => "`sync_run.error_code` in library.db",
    SyncStepName => "`sync_run.last_step` in library.db",
    SyncSummary => "`job.checkpoint_json` of a Last.fm sync in server.db",
    TokenRole => "`session.role` in server.db",
    TranscodeOutcome => "`job.checkpoint_json` of an encode job in server.db",
];

/// Drops each description, which says nothing of the shape, but never a
/// property that happens to be named `description`.
fn without_descriptions(node: &mut Value) {
    match node {
        Value::Object(members) => {
            members.remove("description");
            for (key, value) in members.iter_mut() {
                match (key.as_str(), value) {
                    ("properties", Value::Object(properties)) => {
                        properties.values_mut().for_each(without_descriptions);
                    }
                    (_, value) => without_descriptions(value),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(without_descriptions),
        _ => {}
    }
}

/// The schemas of `kept`, and of every type they are made of, in both
/// directions, as SHA-256 in hex.
fn digest(kept: &[(&str, &str, Define)]) -> String {
    let mut sides = Sides::new();
    let roots: Map<String, Value> = kept
        .iter()
        .map(|(name, _, define)| {
            let (to_server, from_server) = define(&mut sides);
            let both = json!({ TO_SERVER: to_server, FROM_SERVER: from_server });
            ((*name).to_owned(), both)
        })
        .collect();
    let mut to_server = sides.to_server.take_definitions(true);
    deny_unknown_on_to_server(&mut to_server, STRICT_WITHIN_PARAMS);
    let from_server = sides.from_server.take_definitions(true);
    let mut shapes = json!({ "roots": roots, TO_SERVER: to_server, FROM_SERVER: from_server });
    without_descriptions(&mut shapes);
    let text = serde_json::to_string(&in_name_order(shapes)).unwrap();
    crate::hex::encode(&Sha256::digest(text.as_bytes()))
}

#[test]
fn stored_at_rest_shapes_are_unchanged() {
    let digest = digest(STORED_AT_REST);
    assert_eq!(
        digest, EXPECTED_DIGEST,
        "the JSON shape of a type kept at rest changed. What is on disk was written in the old \
         shape, so decide how storage follows (a migration, a new version of what is kept, or \
         why nothing kept is affected) before writing this digest in EXPECTED_DIGEST: {digest}"
    );
}

/// `server.db` and `backup.json` keep a backup's reason as
/// [`BackupReason::as_str`] spells it, which its schema does not show.
#[test]
fn backup_reason_is_kept_as_it_is_spelled() {
    for (reason, kept) in [
        (BackupReason::OnDemand, "on_demand"),
        (BackupReason::BeforeMigration, "before_migration"),
    ] {
        // A new reason fails to build here until it is spelled above.
        match reason {
            BackupReason::OnDemand | BackupReason::BeforeMigration => {}
            BackupReason::Unrecognized(_) => unreachable!(),
        }
        assert_eq!(reason.known_str(), Some(kept));
        assert_eq!(serde_json::to_value(&reason).unwrap(), json!(kept));
        assert_eq!(BackupReason::parse(kept), reason);
    }
}

/// `server.db` keeps a job's state as [`JobState::as_str`] spells it,
/// which its schema does not show.
#[test]
fn job_state_is_kept_as_it_is_spelled() {
    for (state, kept) in [
        (JobState::Queued, "queued"),
        (JobState::Running, "running"),
        (JobState::Canceling, "canceling"),
        (JobState::Succeeded, "succeeded"),
        (JobState::Failed, "failed"),
        (JobState::Canceled, "canceled"),
    ] {
        // A new state fails to build here until it is spelled above.
        match state {
            JobState::Queued
            | JobState::Running
            | JobState::Canceling
            | JobState::Succeeded
            | JobState::Failed
            | JobState::Canceled => {}
        }
        assert_eq!(state.as_str(), kept);
        assert_eq!(serde_json::to_value(state).unwrap(), json!(kept));
    }
}

#[test]
fn stored_at_rest_names_each_type_once_in_order() {
    let names: Vec<_> = STORED_AT_REST.iter().map(|(name, ..)| *name).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(names, sorted);
}

#[test]
fn stored_at_rest_digest_follows_shape_and_not_words() {
    let mut described = json!({
        "description": "Words.",
        "properties": {
            "description": { "type": "string", "description": "More words." },
        },
    });
    without_descriptions(&mut described);
    assert_eq!(
        described,
        json!({ "properties": { "description": { "type": "string" } } })
    );
    let one: &[(&str, &str, Define)] = kept![Awake => "",];
    let other: &[(&str, &str, Define)] = kept![DeviceFormat => "",];
    assert_ne!(digest(one), digest(other));
}

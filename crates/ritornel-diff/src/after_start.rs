//! Stage 2: the v0.1 library against the v0.2 library after its first start, keyed by public
//! UUID. Every expectation is read from v0.1's own rows; nothing is shared with the importer.
//!
//! Identity, structure and plays are checks. Display values, play details, which observations
//! each play groups, heard-as spellings, `is_ours` and successors first start gave to empty
//! entities are drift to sign off.
//! Mismatched keys are v0.2 row IDs, or the fingerprinted UUID of a row v0.2 lacks.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use ritornel_contract::SpotifyStream;
use ritornel_domain::history::{
    ContextKind, DeviceCounter, DeviceLine, EndReason, GROUPER_VERSION, Import, Inputs, Listen,
    LogClock, PlayRule, Received, Role, StreamImport, derive as derive_plays,
};
use ritornel_domain::key::{EndpointKey, ListenerKey, ObservationKey, SourceItemKey};
use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;

use crate::database::{Database, Input};
use crate::{Report, Result};

/// The v0.2 ID of the entity with this UUID, or the UUID when v0.2 has none.
fn key(uuid: &str) -> String {
    format!("coalesce((SELECT id FROM v2.entity WHERE public_uuid={uuid}),{uuid})")
}

fn old(table: &str, id: &str) -> String {
    format!("(SELECT public_id FROM v1.{table} WHERE id={id})")
}

fn new(id: &str) -> String {
    format!("(SELECT public_uuid FROM v2.entity WHERE id={id})")
}

/// The display credit as (artist UUID, credited name, join phrase) in order.
fn credit(side: &str, id: &str) -> String {
    let (artist, uuid) = if side == "v1" {
        ("v1.artist", "public_id")
    } else {
        ("v2.entity", "public_uuid")
    };
    format!(
        "iif({id} IS NULL,NULL,(SELECT json_group_array(json_array(hex(a.{uuid}),
        n.credited_name,n.join_phrase) ORDER BY n.position) FROM {side}.artist_credit_name n
        JOIN {artist} a ON a.id=n.artist_id WHERE n.artist_credit_id={id}))"
    )
}

const SETUP: &str = include_str!("projections/after_start.sql");

const PLAY: &str = "time_anchor,clock_basis,time_precision_ms,zone_name,zone_basis,
    utc_offset_minutes,month_day,local_hour,local_dow,calendar_basis,not_before_ms,not_after_ms,
    evidence_class,ms_played,track_duration_ms,outcome,counts,count_basis,excluded,context_kind,
    context_ref,shuffle";

pub(crate) fn compare(v1: &Path, v2: &Path) -> Result<Report> {
    let mut report = Report::default();
    let source = Input::inspect(v1, "v1", false, &mut report)?;
    let target = Input::inspect(v2, "v2", false, &mut report)?;
    if !(source.clean && target.clean) {
        return Ok(report);
    }
    let manifest = crate::manifest()?;
    let tables = manifest.get("library").ok_or("missing table manifest")?;
    let library = Database::Library;
    library.verify(
        &target.open()?,
        &library.reference()?,
        "v2",
        &mut report,
        tables,
    )?;
    let db = crate::database::scratch()?;
    source.attach(&db, "v1")?;
    target.attach(&db, "v2")?;
    let version: i64 = db.query_row("SELECT max(version) FROM v1.schema_migration", [], |r| {
        r.get(0)
    })?;
    if version != 13 {
        return Err(format!("library.db is at v0.1 schema {version}; only 13 is compared").into());
    }
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_DIRECTONLY;
    db.create_scalar_function("domain_play_is_ours", 1, flags, |ctx| {
        let kind = ctx.get_raw(0).as_str()?;
        is_ours_by_kind().get(kind).copied().ok_or_else(|| {
            rusqlite::Error::UserFunctionError(format!("unknown observation kind: {kind}").into())
        })
    })?;
    db.execute_batch(SETUP)?;
    db.execute_batch("PRAGMA query_only=ON")?;
    meta(&db, &mut report)?;
    for (name, expected, actual) in checks() {
        let name = format!("library.{name} after first start");
        report.require(name, (&db, &expected), (&db, &actual), &[0])?;
    }
    for (name, expected, actual) in drift() {
        let name = format!("library.{name} after first start");
        report.compare(name, (&db, &expected), (&db, &actual), &[0])?;
    }
    Ok(report)
}

fn meta(db: &Connection, report: &mut Report) -> Result<()> {
    let (derived, projected, rebuilt) = db.query_row(
        "SELECT derived_schema_version=?1,projected_catalog_revision=catalog_revision,
        history_rebuild_pending=0 FROM v2.library_meta",
        [ritornel_store::DERIVED_SCHEMA_VERSION],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    for (name, ok) in [
        ("derived schema current", derived),
        ("catalog projected", projected),
        ("history rebuilt", rebuilt),
    ] {
        let name = format!("library.library_meta {name} after first start");
        report.checks.insert(name, ok);
    }
    Ok(())
}

const NONE: &str = "SELECT NULL WHERE 0";

/// Hard checks: an expected and an actual query, each keyed by its first column.
fn checks() -> Vec<(&'static str, String, String)> {
    let uuid = key("o.uuid");
    let release_group = old("release_group", "r.release_group_id");
    let kind_row: String = ["artist", "recording", "release_group", "release", "track"]
        .map(|kind| {
            format!(" WHEN '{kind}' THEN (SELECT public_uuid FROM v2.{kind} WHERE id=e.id)")
        })
        .concat();
    let mut checks = vec![
        (
            "entity kept",
            format!("SELECT {uuid},o.uuid,o.kind,o.uuid FROM old_entity o"),
            format!(
                "SELECT {uuid},o.uuid,e.kind,CASE e.kind{kind_row} END FROM old_entity o
                LEFT JOIN v2.entity e ON e.public_uuid=o.uuid"
            ),
        ),
        (
            "entity none minted",
            NONE.into(),
            "SELECT id,kind FROM v2.entity WHERE public_uuid NOT IN (SELECT uuid FROM old_entity)"
                .into(),
        ),
        (
            "entity_successor keeps v0.1 redirects",
            format!("SELECT {uuid},o.uuid,o.successor FROM old_entity o WHERE o.successor NOTNULL"),
            format!(
                "SELECT {uuid},o.uuid,{} FROM old_entity o
                LEFT JOIN v2.entity e ON e.public_uuid=o.uuid
                LEFT JOIN v2.entity_successor s ON s.entity_id=e.id WHERE o.successor NOTNULL",
                new("s.successor_id")
            ),
        ),
        (
            "entity_successor added only for empty entities",
            NONE.into(),
            "SELECT id,kind FROM added_successor WHERE NOT empty".into(),
        ),
        (
            "entity_successor single hop",
            NONE.into(),
            "SELECT entity_id,kind FROM v2.entity_successor
            WHERE successor_id IN (SELECT entity_id FROM v2.entity_successor)"
                .into(),
        ),
        (
            "track structure",
            format!(
                "SELECT {},t.public_id,{},{},t.display_disc_number,t.display_track_number
                FROM v1.track_appearance t",
                key("t.public_id"),
                old("recording", "t.recording_id"),
                old("release", "t.release_id")
            ),
            format!(
                "SELECT t.id,t.public_uuid,{},{},t.display_disc_number,t.display_track_number
                FROM v2.track t",
                new("t.recording_id"),
                new("t.release_id")
            ),
        ),
        (
            "release grouping",
            format!(
                "SELECT {},r.public_id,{release_group} FROM v1.release r",
                key("r.public_id")
            ),
            format!(
                "SELECT r.id,r.public_uuid,{} FROM v2.release r",
                new("r.release_group_id")
            ),
        ),
        (
            "placement",
            format!(
                "SELECT coalesce((SELECT id FROM v2.source_item WHERE public_uuid=s.public_id),
                s.public_id),s.public_id,{},{},{},{},d.method,d.actor_kind<>'resolver',
                d.needs_review,across_albums(d.evidence_json) FROM v1.assignment a
                JOIN v1.source_item s ON s.id=a.source_item_id
                JOIN v1.identity_decision d ON d.id=a.decision_id
                LEFT JOIN v1.track_appearance t ON t.id=a.appearance_id
                LEFT JOIN v1.release r ON r.id=t.release_id WHERE a.superseded_at_ms IS NULL",
                old("recording", "a.recording_id"),
                old("track_appearance", "a.appearance_id"),
                old("release", "t.release_id"),
                release_group
            ),
            format!(
                "SELECT p.source_item_id,s.public_uuid,{},{},{},{},p.method,p.by_user,
                p.needs_review,p.across_albums FROM v2.placement p
                JOIN v2.source_item s ON s.id=p.source_item_id",
                new("p.recording_id"),
                new("p.track_id"),
                new("p.release_id"),
                new("p.release_group_id")
            ),
        ),
        (
            "placement agrees with track.release_id",
            NONE.into(),
            "SELECT p.source_item_id FROM v2.placement p JOIN v2.track t ON t.id=p.track_id
            WHERE p.release_id IS NOT t.release_id"
                .into(),
        ),
        (
            "placement agrees with release.release_group_id",
            NONE.into(),
            "SELECT p.source_item_id FROM v2.placement p JOIN v2.release r ON r.id=p.release_id
            WHERE p.release_group_id IS NOT r.release_group_id"
                .into(),
        ),
        (
            "play_event kept",
            "SELECT coalesce((SELECT id FROM v2.play_event WHERE public_uuid=o.public_id),
            o.public_id),o.public_id FROM v1.play_event o"
                .into(),
            "SELECT id,public_uuid FROM v2.play_event".into(),
        ),
        (
            "play_event has one primary observation",
            NONE.into(),
            "SELECT id FROM v2.play_event p WHERE (SELECT count(*) FROM v2.play_event_observation o
            WHERE o.play_event_id=p.id AND o.role='primary')<>1"
                .into(),
        ),
        (
            "play_event derived again",
            NONE.into(),
            format!(
                "SELECT id FROM v2.play_event WHERE grouper_version<>{GROUPER_VERSION}
                OR play_rule_version<>{}",
                PlayRule::CURRENT.version
            ),
        ),
    ];
    let credits = |side: &str| {
        let display = credit(side, "t.display_artist_credit_id");
        [
            ("recording", "recording"),
            ("release", "release"),
            ("track_appearance", "track"),
        ]
        .map(|(old_table, table)| {
            if side == "v1" {
                let key = key("t.public_id");
                format!("SELECT {key},t.public_id,{display} FROM v1.{old_table} t")
            } else {
                format!("SELECT t.id,t.public_uuid,{display} FROM v2.{table} t")
            }
        })
        .join(" UNION ALL ")
    };
    checks.push(("display credits", credits("v1"), credits("v2")));
    checks
}

/// Drift, keyed like the checks.
fn drift() -> Vec<(String, String, String)> {
    let mut drift = Vec::new();
    for (table, v1_table, columns) in [
        ("artist", "artist", "display_name,display_sort_name"),
        ("recording", "recording", "display_title"),
        (
            "release_group",
            "release_group",
            "display_first_date,display_first_year",
        ),
        (
            "release",
            "release",
            "display_title,display_date,display_year",
        ),
        ("track", "track_appearance", "display_title"),
    ] {
        drift.push((
            format!("{table} display"),
            format!(
                "SELECT {},x.public_id,{columns} FROM v1.{v1_table} x",
                key("x.public_id")
            ),
            format!("SELECT id,public_uuid,{columns} FROM v2.{table}"),
        ));
    }
    for table in ["artist", "release", "track"] {
        drift.push((
            format!("{table} listed"),
            format!(
                "SELECT {},x.uuid,listed FROM listed_{table} x",
                key("x.uuid")
            ),
            format!("SELECT id,public_uuid,listed FROM v2.{table}"),
        ));
    }
    let play_key = "coalesce((SELECT id FROM v2.play_event WHERE public_uuid=o.public_id),
        o.public_id)";
    drift.push((
        "play_event".into(),
        format!(
            "SELECT {play_key},o.public_id,
            (SELECT public_id FROM v1.listener l WHERE l.id=o.listener_id),{},{},
            (SELECT public_id FROM v1.source_item s WHERE s.id=o.source_item_id),
            event_at_utc_ms,local_date,{PLAY} FROM v1.play_event o",
            old("recording", "o.recording_id"),
            old("track_appearance", "o.appearance_id")
        ),
        format!(
            "SELECT o.id,o.public_uuid,
            (SELECT public_uuid FROM v2.listener l WHERE l.id=o.listener_id),{},{},
            (SELECT public_uuid FROM v2.source_item s WHERE s.id=o.source_item_id),
            event_at_ms,local_date_ymd,{PLAY} FROM v2.play_event o",
            new("o.recording_id"),
            new("o.track_id")
        ),
    ));
    // An observation is its endpoint and the key its reporter gave it.
    drift.push((
        "play_event_observation".into(),
        format!(
            "SELECT {play_key},o.public_id,json_array(hex(e.public_id),hex(h.source_key)),p.role
            FROM v1.play_event_observation p JOIN v1.play_event o ON o.id=p.play_event_id
            JOIN v1.history_observation h ON h.id=p.observation_id
            JOIN v1.history_endpoint e ON e.id=h.endpoint_id"
        ),
        "SELECT o.id,o.public_uuid,json_array(hex(e.public_uuid),hex(h.external_key)),p.role
        FROM v2.play_event_observation p JOIN v2.play_event o ON o.id=p.play_event_id
        JOIN v2.history_observation h ON h.id=p.observation_id
        JOIN v2.history_endpoint e ON e.id=h.endpoint_id"
            .into(),
    ));
    drift.push((
        "play_event heard-as".into(),
        format!(
            "SELECT {play_key},o.public_id,'album',h.ident,a.spelling FROM v1.play_event_album a
            JOIN v1.play_event o ON o.id=a.play_event_id
            JOIN v1_heard_album h ON h.id=a.heard_album_id
            UNION ALL SELECT {play_key},o.public_id,'artist',h.ident,a.spelling
            FROM v1.play_event_artist a JOIN v1.play_event o ON o.id=a.play_event_id
            JOIN v1_heard_artist h ON h.id=a.heard_artist_id"
        ),
        "SELECT o.id,o.public_uuid,'album',h.ident,o.album_spelling FROM v2.play_event o
        JOIN v2_heard_album h ON h.id=o.heard_album_id
        UNION ALL SELECT o.id,o.public_uuid,'artist',h.ident,a.spelling
        FROM v2.play_event_artist a JOIN v2.play_event o ON o.id=a.play_event_id
        JOIN v2_heard_artist h ON h.id=a.heard_artist_id"
            .into(),
    ));
    for heard in ["heard_artist", "heard_album"] {
        let view = |side| format!("SELECT ident,name,library FROM {side}_{heard}");
        drift.push((heard.into(), view("v1"), view("v2")));
    }
    drift.push((
        "play_event is_ours".into(),
        format!(
            "SELECT {play_key},o.public_id,EXISTS (SELECT 1 FROM v1.play_event_observation p
            JOIN old_observation h ON h.id=p.observation_id WHERE p.play_event_id=o.id
            AND p.role='primary' AND domain_play_is_ours(h.kind)) FROM v1.play_event o"
        ),
        "SELECT id,public_uuid,is_ours FROM v2.play_event".into(),
    ));
    drift.push((
        "entity_successor added for empty entities".into(),
        NONE.into(),
        format!(
            "SELECT id,kind,{} FROM added_successor WHERE empty",
            new("successor_id")
        ),
    ));
    drift
}

/// Whether the current domain counts a play as ours, by the kind of its primary observation.
/// v0.1 has no such column, so the expectation comes from deriving one play of each kind.
fn is_ours_by_kind() -> &'static BTreeMap<&'static str, bool> {
    static BY_KIND: OnceLock<BTreeMap<&'static str, bool>> = OnceLock::new();
    BY_KIND.get_or_init(|| {
        let endpoint = EndpointKey::from_raw(1);
        let source_item = SourceItemKey::from_raw(1);
        let kinds = [
            (ObservationKey::from_raw(1), "capture"),
            (ObservationKey::from_raw(2), "scrobble_import"),
            (ObservationKey::from_raw(3), "stream_import"),
            (ObservationKey::from_raw(4), "device_log"),
            (ObservationKey::from_raw(5), "device_counter"),
        ];
        let plays = derive_plays(&Inputs {
            listens: &[Listen {
                observation: ObservationKey::from_raw(1),
                endpoint,
                source_key: vec![1],
                listener: ListenerKey::from_raw(1),
                source_item,
                received: Received {
                    received_at_ms: 1_000,
                    sent_mono_ms: None,
                    sent_boot: None,
                    clock_skew_ms: None,
                },
                zone: None,
                started_at_ms: 1_000,
                ended_at_ms: 201_000,
                started_mono_ms: 100,
                ended_mono_ms: Some(200_100),
                handoff_mono_ms: None,
                boot: [1; 16],
                continues: None,
                ms_played: 200_000,
                track_duration_ms: 200_000,
                end_reason: EndReason::Finished,
                context_kind: ContextKind::Album,
                context_ref: None,
                shuffle: false,
            }],
            imports: &[Import {
                observation: ObservationKey::from_raw(2),
                endpoint,
                listener: ListenerKey::from_raw(2),
                source_item,
                played_at_ms: 500_000,
                echo_of: Vec::new(),
                key: vec![2],
                artist: "Artist".into(),
                title: "Import".into(),
            }],
            device_lines: &[DeviceLine {
                observation: ObservationKey::from_raw(4),
                endpoint,
                listener: ListenerKey::from_raw(4),
                source_item,
                ended_wall_s: Some(900),
                position_ms: Some(180_000),
                length_ms: Some(180_000),
                written_at_ms: 1_000,
                read_at_ms: 1_000_000,
                log_clock: LogClock::Utc,
                read_clock: None,
                possible_repeat: false,
                host_zone: None,
            }],
            device_counters: &[DeviceCounter {
                observation: ObservationKey::from_raw(5),
                endpoint,
                listener: ListenerKey::from_raw(5),
                source_item,
                not_before_ms: 1_000,
                not_after_ms: 2_000,
            }],
            bindings: &HashMap::new(),
            corrections: &[],
            zone_periods: &[],
            rule: PlayRule::CURRENT,
            streams: &[StreamImport {
                observation: ObservationKey::from_raw(3),
                endpoint,
                listener: ListenerKey::from_raw(3),
                source_item,
                key: vec![3],
                record: SpotifyStream {
                    ended_at: 800_000,
                    ms_played: 180_000,
                    title: "Stream".into(),
                    artist: "Artist".into(),
                    album: None,
                    track_uri: "spotify:track:1".into(),
                    reason_start: None,
                    reason_end: Some("trackdone".into()),
                    shuffle: None,
                    skipped: None,
                    offline: None,
                    offline_timestamp: None,
                    incognito: None,
                    hardware_kind: None,
                    platform: None,
                    via: None,
                },
            }],
            lengths: &HashMap::new(),
        });
        let mut map = BTreeMap::new();
        for play in plays {
            if let Some((obs, _)) = play
                .observations
                .iter()
                .find(|(_, role)| *role == Role::Primary)
                && let Some((_, kind)) = kinds.iter().find(|(id, _)| id == obs)
            {
                map.insert(*kind, play.is_ours);
            }
        }
        map
    })
}

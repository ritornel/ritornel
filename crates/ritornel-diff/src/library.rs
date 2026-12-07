//! Independent read projections from the last v0.1 layout to the current library.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;
use std::time::Duration;

use ritornel_contract::SpotifyStream;
use ritornel_domain::history::{
    ContextKind, DeviceCounter, DeviceLine, EndReason, Import, Inputs, Listen, LogClock, PlayRule,
    Received, Role, StreamImport, derive as derive_plays,
};
use ritornel_domain::key::{EndpointKey, ListenerKey, ObservationKey, SourceItemKey};
use ritornel_migrate::library_db::{IN_PLACE, exclude_kept_artists, in_place};
use ritornel_migrate::server_db::referenced_artist_uuids_in;
use ritornel_store::{Id, migrate};
use rusqlite::backup::Backup;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::coverage::Coverage;
use crate::{Input, Layout, Report, Result, Tables};

const MIGRATED_DERIVED_SCHEMA_VERSION: i64 = 0;
const _: () = assert!(MIGRATED_DERIVED_SCHEMA_VERSION < ritornel_store::DERIVED_SCHEMA_VERSION);

const RETIRED_SETTINGS: &[&str] = &[
    "identity.resolution_pending",
    "corrections.layout_version",
    "corrections.layouts_pending",
    "corrections.reader_version",
    "corrections.proposer_version",
];

const PLACEMENT: &str = "(SELECT a.source_item_id,a.recording_id,a.appearance_id AS track_id,
    ta.release_id,rel.release_group_id,
    d.method,d.actor_kind <> 'resolver' AS by_user,d.needs_review,across_albums(d.evidence_json)
    AS across_albums,a.rev FROM assignment a JOIN identity_decision d ON d.id=a.decision_id
    LEFT JOIN track_appearance ta ON ta.id=a.appearance_id
    LEFT JOIN release rel ON rel.id=ta.release_id
    WHERE a.superseded_at_ms IS NULL)";

const ENTITIES: &[(&str, &str, i64)] = &[
    ("artist", "artist", 1),
    ("recording", "recording", 2),
    ("release_group", "release_group", 3),
    ("release", "release", 4),
    ("track_appearance", "track", 5),
];

// The negative intermediate IDs used by the UNIQUE remaps disappear in the second pass.
// For heard_artist and heard_album that pass flips negative intermediate results only.
const REMAPS: &[(&str, &str, i64, bool)] = &[
    ("artist", "id", 1, false),
    ("recording", "id", 2, false),
    ("release_group", "id", 3, false),
    ("release", "id", 4, false),
    ("track_appearance", "id", 5, false),
    ("release_group", "display_release_id", 4, false),
    ("release", "release_group_id", 3, false),
    ("track_appearance", "recording_id", 2, false),
    ("track_appearance", "release_id", 4, false),
    ("artist_credit_name", "artist_id", 1, false),
    ("artist_key", "artist_id", 1, false),
    ("artist_picture", "artist_id", 1, false),
    ("placement", "recording_id", 2, false),
    ("placement", "track_id", 5, false),
    ("placement", "release_id", 4, false),
    ("placement", "release_group_id", 3, false),
    ("play_event", "recording_id", 2, false),
    ("play_event", "appearance_id", 5, false),
    ("history_adjustment", "recording_id", 2, false),
    ("history_adjustment", "track_id", 5, false),
    ("heard_artist", "artist_id", 1, true),
    ("heard_artist", "library_artist_id", 1, false),
    ("heard_album", "release_group_id", 3, true),
    ("heard_album", "library_group_id", 3, false),
    ("listener_rating", "recording_id", 2, false),
    ("sync_object", "appearance_id", 5, false),
    ("sync_action", "appearance_id", 5, false),
    ("search_text", "rowid", 5, false),
];

const DISCARDS: &[(&str, &str)] = &[
    ("schema_migration", "version name checksum applied_at_ms"),
    ("library_command", "id"), // Only the receipt rowid retires. Its command UUID survives.
    // Detail revisions retired with their rows; the envelope/run owns the surviving revision.
    ("observation_listen", "rev"),
    ("observation_import", "rev"),
    ("observation_import_stream", "rev"),
    ("observation_device_log", "rev"),
    ("observation_device_counter", "rev"),
    ("correction_recording", "rev"),
    ("stream_device", "rev"),
    ("source_item", "current_recording_id"),
    ("artist_key", "decision_id"),
    ("artist_credit_name", "id"),
    ("assignment", "id effective_from_ms superseded_by_id"),
    ("device_counter_observed", "rev"),
    (
        "identity_decision",
        "id entity_kind entity_id target_entity_id action actor_session_pid decided_at_ms rev
        normalizer_version penalty_vector_json rationale resolver_version
        runner_up_gap score source_item_id",
    ),
    ("answer_dependency", "id rev"),
    ("answer_join", "id rev"),
    ("answer_redirect", "id rev"),
    ("answer_rule", "kind rev withdrawn_by_answer_id"),
    ("answer_rule_item", "id rev"),
    ("answer_value", "rev withdrawn_by_answer_id"),
    ("metadata_edit", "ordinal"),
    ("metadata_source", "precedence rev"),
    ("metadata_claim", "id source_item_id"),
    ("identifier_claim", "id source_item_id"),
    (
        "proposal",
        "anchor_item_id fingerprint folder group_public_id id kind proposer_version
        public_id rev source_instance_id",
    ),
    ("proposal_item", "id proposal_id rev source_item_id"),
    (
        "proposal_candidate",
        "artist change country first_date id media onto_json ordinal primary_type
        proposal_id release_group_mbid release_mbid releases rev title values_json",
    ),
    (
        "proposal_evidence",
        "disc_id id lookup_response_id proposal_id rev role",
    ),
    (
        "evidence_claim",
        "field id lookup_response_id ordinal reader_version release_mbid rev value",
    ),
    (
        "evidence_disc",
        "disc_id folder found_json id layout_version lead_out provisional rev
        source_instance_id track_offsets_json whole_file",
    ),
    (
        "evidence_disc_item",
        "evidence_disc_id id position rev source_item_id",
    ),
    ("listener_zone_period", "rev"),
    ("history_cursor", "id rev"),
    ("import_run_event", "rev"),
    (
        "play_event_album",
        "id listener_id counted local_date event_at_utc_ms rev",
    ),
];

fn identity_helpers(db: &Connection) -> Result<()> {
    let rows = ENTITIES
        .iter()
        .map(|(table, kind, tag)| {
            let (redirect, canonical) = if *tag == 3 {
                ("NULL", "id")
            } else {
                ("redirect_to_id", "canonical_id")
            };
            format!(
                "SELECT '{kind}' AS kind,'{table}' AS old_kind,id AS old_id,
            id*8+{tag} AS entity_id,{redirect} AS old_redirect,{redirect}*8+{tag} AS redirect_id,
            {canonical}*8+{tag} AS successor_id,public_id AS public_uuid,rev FROM {table}"
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    db.execute_batch(&format!(
        "CREATE TEMP VIEW catalog_entities AS {rows};
        CREATE TEMP VIEW expected_entity AS SELECT entity_id AS id,kind,public_uuid,rev
            FROM catalog_entities;
        CREATE TEMP TABLE expected_entity_successor AS SELECT entity_id,kind,successor_id,rev
            FROM catalog_entities WHERE old_redirect IS NOT NULL AND entity_id<>successor_id;
        CREATE UNIQUE INDEX temp.successor_entity ON expected_entity_successor(entity_id);
        CREATE TEMP TABLE before_answer(item,recording,track,album,album_group,rev,ended);"
    ))?;
    let mut read =
        db.prepare("SELECT before_json,rev,answered_at_ms FROM answer WHERE verb<>'undo'")?;
    let mut answers = read.query([])?;
    let mut insert = db.prepare("INSERT INTO before_answer VALUES(?1,?2,?3,?4,?5,?6,?7)")?;
    while let Some(row) = answers.next()? {
        let record: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
        for item in record
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = |key: &str| item.get(key).and_then(Value::as_i64);
            let entity = |key, tag| id(key).and_then(|n| n.checked_mul(8)?.checked_add(tag));
            insert.execute(params![
                id("item"),
                entity("recording", 2),
                entity("appearance", 5),
                entity("release", 4),
                entity("group", 3),
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?
            ])?;
        }
    }
    db.execute_batch(include_str!("projections/membership.sql"))?;
    db.execute_batch(include_str!("projections/curation.sql"))?;
    Ok(())
}

fn skips(has_choices: bool, hub: bool) -> String {
    let cols = "id,target_id,action_uuid,sync_object_id,signature,updated_at_ms,rev";
    let existing = if has_choices {
        format!("SELECT {cols} FROM device_skip_choice")
    } else {
        "SELECT NULL AS id,NULL AS target_id,NULL AS action_uuid,NULL AS sync_object_id,
            NULL AS signature,NULL AS updated_at_ms,NULL AS rev WHERE 0"
            .into()
    };
    if !hub {
        return format!("({existing})");
    }
    format!(
        "(WITH existing AS ({existing}) SELECT {cols} FROM existing UNION ALL
        SELECT (SELECT coalesce(max(id),0) FROM existing)
            + row_number() OVER (ORDER BY c.target_pid,c.action_pid),t.id,c.action_pid,
            c.sync_object_id,c.signature,c.updated_at_ms,m.rev FROM hub.sync_choice c
        JOIN sync_target t ON t.public_id=c.target_pid CROSS JOIN library_meta m
        WHERE c.choice='skip')"
    )
}

fn function_flags() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_DIRECTONLY
}

/// A claim collection has no ordering. Keep each member's type, content and multiplicity.
pub(super) fn register_comparison_functions(db: &Connection) -> rusqlite::Result<()> {
    crate::records::register_reader(db, function_flags())?;
    db.create_scalar_function("ordered_claims", 1, function_flags(), |ctx| {
        let json = ctx.get_raw(0).as_str()?;
        let mut claims: Vec<&serde_json::value::RawValue> = serde_json::from_str(json)
            .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
        claims.sort_unstable_by_key(|claim| claim.get());
        serde_json::to_string(&claims).map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))
    })
}

fn legacy_table(table: &str) -> &str {
    match table {
        "device" => "sync_target",
        "device_identity" => "sync_target_identity",
        "device_epoch" => "sync_target_epoch",
        "device_object" => "sync_object",
        "device_unmanaged" => "sync_unmanaged",
        "image" => "picture",
        "revision_image" => "revision_picture",
        "artist_image" => "artist_picture",
        "track" => "track_appearance",
        _ => table,
    }
}

fn legacy_column<'a>(table: &str, col: &'a str) -> &'a str {
    match (table, col) {
        ("curation_decision" | "entity" | "source", "public_uuid") => "public_uuid",
        (
            "history_observation",
            "public_uuid"
            | "external_key"
            | "continues_external_key"
            | "device_object_id"
            | "captured_at_ms"
            | "received_at_ms"
            | "sent_at_ms"
            | "local_date_ymd",
        ) => col,
        (
            "history_adjustment",
            "track_id" | "actor_session_uuid" | "target_from_ms" | "target_to_ms",
        ) => col,
        (_, "public_uuid") => "public_id",
        (_, "library_uuid") => "library_id",
        (_, "captured_at_ms") => "captured_at_utc_ms",
        ("history_ingest_conflict", "received_at_ms") => "received_at_utc_ms",
        (_, "sent_at_ms") => "sent_at_utc_ms",
        (_, "target_from_ms") => "target_from_utc_ms",
        (_, "target_to_ms") => "target_to_utc_ms",
        (_, "event_at_ms") => "event_at_utc_ms",
        (_, "local_date_ymd") => "local_date",
        (_, "device_id") => "target_id",
        (_, "device_object_id") => "sync_object_id",
        (_, "track_id") if table != "placement" => "appearance_id",
        (_, "image_id") => "picture_id",
        (_, "display_image_id") => "display_picture_id",
        (_, "external_key") => "source_key",
        (_, "continues_external_key") => "continues_source_key",
        (_, "usb_product_id") => "usb_pid",
        (_, "usb_vendor_id") => "usb_vid",
        (_, "device_run_nonce" | "session_uuid") => "session_pid",
        (_, "inventory_uuid") => "inventory_pid",
        (_, "job_uuid") => "job_pid",
        (_, "player_uuid") => "player_pid",
        (_, "root_uuid") => "root_pid",
        (_, "rule_uuid") => "rule_pid",
        ("sync_run", "command_uuid") => "command_id",
        ("listener_rating", "actor_session_uuid") => "actor_session_pid",
        _ => col,
    }
}

pub(super) fn projection(
    table: &str,
    layout: &mut Layout,
    version: Option<usize>,
    hub: bool,
) -> Result<String> {
    let before = |n| version.is_some_and(|v| v < n);
    let table = if version.is_some() {
        legacy_table(table)
    } else {
        table
    };
    let legacy = before(15);
    let artist = if legacy {
        "n.artist_id*8+1"
    } else {
        "n.artist_id"
    };
    let credit = |id: &str| {
        format!(
            "(SELECT json_group_array(json_array(n.position,{artist},
        n.credited_name,n.join_phrase) ORDER BY n.position) FROM artist_credit_name n
        WHERE n.artist_credit_id=t.{id})"
        )
    };
    if version.is_some()
        && matches!(
            table,
            "artist_tile_shelf" | "listener_recording_state" | "album_play_totals"
        )
    {
        let cols = layout
            .columns
            .iter()
            .map(|c| format!("NULL AS \"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(format!("SELECT {cols} WHERE 0"));
    }
    let mut columns = Vec::new();
    for (i, col) in layout.columns.iter().enumerate() {
        let col = if version.is_some() {
            legacy_column(table, col)
        } else {
            col
        };
        let expression = match (table, col) {
            ("library_meta", "derived_schema_version") if version.is_some() => {
                MIGRATED_DERIVED_SCHEMA_VERSION.to_string()
            }
            ("library_meta", "normalizer_version") if version.is_some() => {
                "coalesce((SELECT normalizer_version(value_json)
                 FROM library_setting WHERE key='identity.versions'),1)"
                    .into()
            }
            ("artist", "listed") if version.is_some() => "0".into(),
            ("artist", "filed_name") if version.is_some() => "NULL".into(),
            ("release", "listed" | "plays") if version.is_some() => "0".into(),
            (
                "release",
                "tile_key" | "filed_artist" | "filed_title" | "plain_title" | "sort_year"
                | "added_at_ms",
            ) if version.is_some() => "NULL".into(),
            ("track_appearance", "listed") if version.is_some() => "0".into(),
            (
                "track_appearance",
                "filed_title" | "filed_album_artist" | "album_year" | "album_title" | "plays",
            ) if version.is_some() => "NULL".into(),
            ("listener", "zone_periods_json") if version.is_some() => {
                "canonical_record((SELECT json_group_array(json_object(
                    'zone', z.zone_name, 'fromMs', z.valid_from_ms, 'toMs', z.valid_to_ms
                 ) ORDER BY z.valid_from_ms IS NOT NULL, z.valid_from_ms, z.zone_name, z.id)
                 FROM listener_zone_period z WHERE z.listener_id=t.id))"
                    .into()
            }
            ("listener", "zone_periods_json") => "canonical_record(t.zone_periods_json)".into(),
            ("history_endpoint", "cursor_json") if version.is_some() => {
                "(SELECT c.cursor_json FROM history_cursor c WHERE c.endpoint_id=t.id)".into()
            }
            ("history_endpoint", "cursor_updated_at_ms") if version.is_some() => {
                "(SELECT c.updated_at_ms FROM history_cursor c WHERE c.endpoint_id=t.id)".into()
            }
            ("import_run", "state") if version.is_some() => {
                "coalesce((SELECT e.state FROM import_run_event e
                  WHERE e.run_id=t.id ORDER BY e.id DESC LIMIT 1),'applied')"
                    .into()
            }
            ("import_run", "applied_at_ms") if version.is_some() => {
                "coalesce((SELECT e.at_ms FROM import_run_event e
                  WHERE e.run_id=t.id AND e.state='applied' ORDER BY e.id ASC LIMIT 1),
                  t.created_at_ms)"
                    .into()
            }
            ("import_run", "undone_at_ms") if version.is_some() => {
                "(SELECT CASE WHEN e.state='undone' THEN e.at_ms END FROM import_run_event e
                  WHERE e.run_id=t.id ORDER BY e.id DESC LIMIT 1)"
                    .into()
            }
            ("play_event", "heard_album_id") if version.is_some() => {
                "(SELECT a.heard_album_id FROM play_event_album a WHERE a.play_event_id=t.id)"
                    .into()
            }
            ("play_event", "album_spelling") if version.is_some() => {
                "(SELECT a.spelling FROM play_event_album a WHERE a.play_event_id=t.id)".into()
            }
            ("picture", "dominant_color") if version.is_some() => "NULL".into(),
            ("sync_object", "replaces_object_id") if version.is_some() => {
                "(SELECT old_object FROM replacements WHERE new_object=t.id)".into()
            }
            ("sync_action", "object_key") if version.is_some() => {
                "CASE WHEN t.id NOT IN (SELECT action FROM mtp_placeholders)
                 THEN t.object_key END"
                    .into()
            }
            ("play_event", "is_ours") if version.is_some() => {
                "EXISTS (SELECT 1 FROM play_event_observation peo
                 JOIN expected_history_observation o ON o.id=peo.observation_id
                 WHERE peo.play_event_id=t.id AND peo.role='primary'
                   AND domain_play_is_ours(o.kind))"
                    .into()
            }
            ("device_counter_snapshot", "read_id") if version.is_some() => {
                "CASE WHEN t.read_id IS NOT NULL THEN
                 t.read_id+(SELECT coalesce(max(id),0) FROM expected_device_read WHERE kind='log')
                 END"
                .into()
            }
            ("history_observation", "record") if version.is_some() => {
                "legacy_record(t.kind,t.payload_json,t.fields)".into()
            }
            ("history_observation", "record") => {
                "CASE WHEN t.kind IN ('capture','correction') THEN t.record
                 ELSE canonical_record(t.record) END"
                    .into()
            }
            ("history_observation", "host_zone") if version.is_some() => {
                "CASE WHEN t.kind='device_log' THEN log_host_zone(t.payload_json) END".into()
            }
            (_, "content_zstd" | "raw_zstd" | "body_zstd" | "payload_zstd")
                if version.is_none() =>
            {
                format!("zstd_decompress(t.{col})")
            }
            ("lookup_response", "body_zstd") if version.is_some() => "CAST(t.body AS BLOB)".into(),
            ("source_item_revision", "payload_zstd") if version.is_some() => {
                "CAST(t.payload_json AS BLOB)".into()
            }
            (
                "source_item_revision",
                "container" | "scan_error_kind" | "scan_error_message" | "opus_output_gain_q8",
            ) if version.is_some() => {
                let path = match col {
                    "container" => "/container",
                    "scan_error_kind" => "/error/kind",
                    "scan_error_message" => "/error/message",
                    _ => "/audio/opus_output_gain_q8",
                };
                format!("revision_scalar(t.payload_json,'{path}')")
            }
            ("artist_picture", "folder_id") if version.is_some() => {
                "(SELECT id FROM folder_ids WHERE role='pictures' AND old_id=t.folder_id)".into()
            }
            ("source_item_facts", "claims_json") => "ordered_claims(t.claims_json)".into(),
            ("artist_credit", "id") | ("artist_credit_name", "artist_credit_id") => credit(col),
            ("artist_credit_name", "id") => {
                let parent = layout
                    .columns
                    .iter()
                    .position(|c| c == "artist_credit_id")
                    .ok_or("missing credit ID")?;
                layout.key = vec![parent, i];
                "t.position".into()
            }
            (_, "display_artist_credit_id") => format!("iif(t.{col} IS NULL,NULL,{})", credit(col)),
            ("source_item", "current_recording_id") if legacy => {
                "(SELECT coalesce(s.successor_id,a.recording_id*8+2) FROM assignment a
                LEFT JOIN expected_entity_successor s ON s.entity_id=a.recording_id*8+2
                WHERE a.source_item_id=t.id AND a.superseded_at_ms IS NULL)"
                    .into()
            }
            ("sync_object", "last_observed_at_ms") if before(14) => {
                "(SELECT observed_at_ms FROM device_counter_observed WHERE sync_object_id=t.id)"
                    .into()
            }
            ("sync_target", "ejected_at_ms") if hub && !before(14) => {
                "coalesce(t.ejected_at_ms,e.ejected_at_ms)".into()
            }
            ("sync_target", "ejected_at_ms") if before(14) => {
                if hub { "e.ejected_at_ms" } else { "NULL" }.into()
            }
            ("sync_target", "rev") if hub => {
                let current = if !before(14) {
                    "t.ejected_at_ms"
                } else {
                    "NULL"
                };
                format!(
                    "iif({current} IS NULL AND e.ejected_at_ms IS NOT NULL,
                    (SELECT rev FROM library_meta),t.rev)"
                )
            }
            ("library_meta", "history_rebuild_pending") if version.is_some() => "0".into(),
            ("library_meta", "history_input_revision") if legacy => "t.rev".into(),
            ("library_meta", "catalog_revision") if before(16) => "t.rev".into(),
            ("library_meta", "projected_catalog_revision") if before(16) => {
                "iif(EXISTS(SELECT 1 FROM library_setting WHERE key='identity.resolution_pending')
                OR EXISTS(SELECT 1 FROM source_item WHERE item_kind='file' AND current_revision_id
                IS NOT NULL),0,t.rev)"
                    .into()
            }
            _ => match REMAPS
                .iter()
                .find(|(t, c, _, _)| legacy && t == &table && *c == col)
            {
                Some((_, _, tag, true)) => format!("abs(t.{col}*8+{tag})"),
                Some((_, _, tag, false)) => format!("t.{col}*8+{tag}"),
                None => format!("t.{col}"),
            },
        };
        columns.push(expression);
    }
    let from = match table {
        "library_revision" if version.is_some() => {
            let catalog = if before(16) {
                "c.rev"
            } else {
                "c.catalog_revision"
            };
            format!(
                "(SELECT r.rev,r.method,r.client_kind AS actor_kind,
                r.client_session_pid AS actor_session_uuid,r.committed_at_ms,
                coalesce(c.command_id,r.command_id) AS command_uuid,c.request_fingerprint,
                c.result_json,coalesce({catalog},0) AS catalog_revision
                FROM library_revision r LEFT JOIN library_command c ON c.rev=r.rev)"
            )
        }
        "placement" if version.is_some() => PLACEMENT.into(),
        "device_skip_choice" if version.is_some() => skips(!before(14), hub),
        "device_read"
        | "source"
        | "sidecar"
        | "source_item_facts"
        | "history_observation"
        | "history_observation_raw"
        | "history_adjustment"
        | "history_adjustment_target"
        | "import_run_stream"
            if version.is_some() =>
        {
            format!("expected_{table}")
        }
        "entity"
        | "entity_successor"
        | "entity_origin_memory"
        | "entity_emptied_memory"
        | "curation_decision"
            if legacy =>
        {
            format!("expected_{table}")
        }
        _ => table.into(),
    };
    let tail = match table {
        "sync_target" if hub => " LEFT JOIN hub.sync_eject e ON e.target_pid=t.public_id".into(),
        "library_setting" if before(16) => {
            format!(" WHERE t.key NOT IN ('{}')", RETIRED_SETTINGS.join("','"))
        }
        "entity" | "artist" if version.is_some() => {
            let col = if table == "entity" { "entity_id" } else { "id" };
            format!(" WHERE t.id NOT IN (SELECT {col} FROM temp.pruned_artist)")
        }
        "artist_credit" | "artist_credit_name" if version.is_some() => {
            let col = if table == "artist_credit" {
                "id"
            } else {
                "artist_credit_id"
            };
            format!(" WHERE t.{col} NOT IN (SELECT id FROM temp.pruned_artist_credit)")
        }
        _ => String::new(),
    };
    Ok(format!("SELECT {} FROM {from} t{tail}", columns.join(", ")))
}

pub(super) fn compare(
    input: &Input,
    server: Option<&Input>,
    target: &Connection,
    reference: &Connection,
    tables: &Tables,
    report: &mut Report,
) -> Result<()> {
    let source = input.open()?;
    let version = migrate::check_compatible(&source, &IN_PLACE)?;
    if version == 0 {
        return Err("missing v0.1 library migration ledger".into());
    }
    let mut old = crate::database::scratch()?;
    let schema = if version < 13 {
        // Only pre-v12 libraries need a writable copy. No scratch files are created.
        let mut frozen = crate::database::scratch()?;
        in_place(&mut frozen, version)?;
        let fields = crate::database::fields(&source, "main")?;
        if let Some((table, col)) = fields
            .symmetric_difference(&crate::database::fields(&frozen, "main")?)
            .next()
        {
            return Err(format!("unexpected v0.1 schema difference: {table}.{col}").into());
        }
        Backup::new(&source, &mut old)?.run_to_completion(256, Duration::ZERO, None)?;
        in_place(&mut old, 13)?;
        for (table, col) in fields.difference(&crate::database::fields(&old, "main")?) {
            report.count(
                &source,
                &format!("library.{table}.{col} retired before v12"),
                table,
            )?;
        }
        "main"
    } else {
        input.attach(&old, "legacy")?;
        "legacy"
    };
    if let Some(server) = server {
        server.attach(&old, "hub")?;
    }
    let coverage = Coverage::start(&mut old, schema)?;
    crate::records::register_legacy(&old, function_flags())?;
    old.create_scalar_function("across_albums", 1, function_flags(), |ctx| {
        let value: Value = serde_json::from_str(&ctx.get::<String>(0)?)
            .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
        Ok(value.get("across_albums").is_some_and(|v| !v.is_null()))
    })?;
    old.create_scalar_function("normalizer_version", 1, function_flags(), |ctx| {
        let map: serde_json::Map<String, Value> = serde_json::from_str(&ctx.get::<String>(0)?)
            .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
        match map.get("normalizer") {
            None | Some(Value::Null) => Ok(1),
            Some(v) => v
                .as_i64()
                .filter(|&n| n > 0)
                .ok_or_else(|| rusqlite::Error::UserFunctionError("invalid normalizer".into())),
        }
    })?;
    old.create_scalar_function("uuid_text", 1, function_flags(), |ctx| {
        Ok(ctx
            .get::<Option<[u8; 16]>>(0)?
            .map(|id| Id::from_bytes(id).to_string()))
    })?;
    old.create_scalar_function("legacy_read_group_uuid", 1, function_flags(), |ctx| {
        let mut hash = blake3::Hasher::new();
        hash.update(b"ritornel-v01-device-log-read");
        hash.update(&ctx.get::<i64>(0)?.to_le_bytes());
        let mut uuid = [0_u8; 16];
        uuid.copy_from_slice(&hash.finalize().as_bytes()[..16]);
        Ok(uuid)
    })?;
    old.create_scalar_function("domain_play_is_ours", 1, function_flags(), |ctx| {
        let kind = ctx.get_raw(0).as_str()?;
        domain_is_ours_by_kind().get(kind).copied().ok_or_else(|| {
            rusqlite::Error::UserFunctionError(format!("unknown observation kind: {kind}").into())
        })
    })?;
    if version < 15 {
        identity_helpers(&old)?;
    }
    if version < 16 {
        old.execute_batch(include_str!("projections/facts.sql"))?;
        for key in RETIRED_SETTINGS {
            report.count(
                &old,
                &format!("library.library_setting retired {key}"),
                &format!("library_setting WHERE key='{key}'"),
            )?;
        }
    } else {
        old.execute_batch(
            "CREATE TEMP VIEW legacy_claim_facts AS SELECT revision_id,
            extractor_version,claims_json,has_mbid,has_original_date_year,rev
            FROM source_item_facts",
        )?;
    }
    old.create_scalar_function("matches_upload", 3, function_flags(), |ctx| {
        let key = ctx.get_raw(0).as_str()?;
        let Some(plan) = key
            .strip_prefix("pending:")
            .and_then(|s| s.parse::<Id>().ok())
        else {
            return Ok(false);
        };
        let mut hash = blake3::Hasher::new();
        hash.update(b"ritornel-sync-run-action");
        hash.update(&ctx.get::<[u8; 16]>(1)?);
        hash.update(plan.as_bytes());
        Ok(hash.finalize().as_bytes().first_chunk() == Some(&ctx.get::<[u8; 16]>(2)?))
    })?;
    old.execute_batch(include_str!("projections/devices.sql"))?;
    old.execute_batch(include_str!("projections/sources.sql"))?;
    old.execute_batch(include_str!("projections/history.sql"))?;
    prune_orphan_artists(&old, version < 15, server.is_some(), report)?;
    old.execute_batch("PRAGMA query_only=ON")?;
    report.checks.insert(
        "library.listen detail agrees with payload".into(),
        crate::records::listens_agree(&old)?,
    );
    for (name, sql) in [
        (
            "command receipts agree with revisions",
            "SELECT NOT EXISTS (SELECT 1 FROM library_command c
             LEFT JOIN library_revision r ON r.rev=c.rev WHERE r.rev IS NULL
             OR r.method <> c.method OR r.committed_at_ms <> c.created_at_ms
             OR (r.command_id IS NOT NULL AND r.command_id <> c.command_id))",
        ),
        (
            "MTP placeholders identify unfinished uploads",
            "SELECT NOT EXISTS (SELECT 1 FROM mtp_placeholders WHERE NOT valid)",
        ),
        (
            "stream detail agrees with payload",
            "SELECT NOT EXISTS (SELECT 1 FROM stream_fields s JOIN history_observation o
              ON o.id=s.observation_id WHERE NOT stream_agrees(o.payload_json,s.fields))",
        ),
        (
            "stream devices belong to their import run",
            "SELECT NOT EXISTS (SELECT 1 FROM stream_device d WHERE NOT EXISTS
             (SELECT 1 FROM import_run_stream r WHERE (r.run_id,r.observation_id)
                = (d.run_id,d.observation_id)))",
        ),
        (
            "sidecars have current evidence",
            "SELECT NOT EXISTS (
            SELECT 1 FROM sidecar s WHERE NOT EXISTS (SELECT 1 FROM sidecar_revision r
            WHERE r.sidecar_id=s.id AND r.id=s.current_revision_id))",
        ),
        (
            "device_log observations agree with their device object",
            "SELECT NOT EXISTS (
            SELECT 1 FROM observation_device_log d
            JOIN history_observation o ON o.id=d.observation_id
            LEFT JOIN sync_object s ON s.id=d.sync_object_id
            LEFT JOIN sync_target st ON st.id=s.target_id
            WHERE d.sync_object_id IS NOT NULL
              AND (o.source_item_id IS NULL OR o.source_item_id IS NOT s.source_item_id
                   OR st.endpoint_id IS NOT o.endpoint_id))",
        ),
    ] {
        report.checks.insert(
            format!("library.{name}"),
            old.query_row(sql, [], |r| r.get(0))?,
        );
    }
    if server.is_some() {
        let conflict = if version >= 14 {
            " OR t.ejected_at_ms<>e.ejected_at_ms"
        } else {
            ""
        };
        let ok: bool = old.query_row(
            &format!(
                "SELECT NOT EXISTS (
            SELECT 1 FROM hub.sync_choice c LEFT JOIN sync_target t ON t.public_id=c.target_pid
            WHERE c.choice='skip' AND t.id IS NULL UNION ALL
            SELECT 1 FROM hub.sync_eject e LEFT JOIN sync_target t ON t.public_id=e.target_pid
            WHERE t.id IS NULL{conflict})"
            ),
            [],
            |r| r.get(0),
        )?;
        report
            .checks
            .insert("library.server sync targets".into(), ok);
    }
    report.count(
        &old,
        "library.assignment superseded",
        "assignment WHERE superseded_at_ms IS NOT NULL",
    )?;
    report.count(
        &old,
        "library.identity_decision retired",
        "identity_decision",
    )?;
    report.count(
        &source,
        "library.schema_migration replaced",
        "schema_migration",
    )?;
    let mut retired = source.prepare(
        "SELECT name FROM sqlite_schema WHERE type='table'
        AND name IN ('answer','answer_rule','answer_rule_item','answer_dependency','answer_join',
            'answer_redirect','answer_value','metadata_edit','identity_exclusion',
            'alias_observation','metadata_source','metadata_claim','identifier_claim',
            'device_counter_observed')",
    )?;
    for table in retired.query_map([], |row| row.get::<_, String>(0))? {
        let table = table?;
        report.count(&source, &format!("library.{table} retired"), &table)?;
    }
    for table in tables.keys().filter(|t| *t != "schema_migration") {
        let mut layout = Layout::new(reference, table)?;
        let expected = projection(table, &mut layout, Some(version), server.is_some())?;
        let actual = projection(table, &mut layout, None, false)?;
        report.compare(
            format!("library.{table}"),
            (&old, &expected),
            (target, &actual),
            &layout.key,
        )?;
    }
    coverage.finish(&old, "library", DISCARDS, report)
}

fn prune_orphan_artists(
    db: &Connection,
    legacy: bool,
    has_hub: bool,
    report: &mut Report,
) -> Result<()> {
    let (eid, p) = if legacy {
        ("a.id * 8 + 1", "expected_")
    } else {
        ("a.id", "")
    };
    db.execute_batch(&format!(
        "CREATE TEMP TABLE pruned_artist (
           id INTEGER PRIMARY KEY, entity_id INTEGER NOT NULL UNIQUE);
         INSERT INTO temp.pruned_artist (id, entity_id) SELECT a.id, {eid} FROM artist a
         WHERE a.id NOT IN (SELECT artist_id FROM artist_picture)
           AND a.id NOT IN (SELECT artist_id FROM artist_key)
           AND a.id NOT IN (SELECT artist_id FROM heard_artist WHERE artist_id IS NOT NULL
             UNION SELECT library_artist_id FROM heard_artist
             WHERE library_artist_id IS NOT NULL)
           AND a.id NOT IN (SELECT artist_id FROM artist_credit_name WHERE artist_credit_id IN (
             SELECT artist_credit_id FROM artist_credit_name
             GROUP BY artist_credit_id HAVING count(DISTINCT artist_id) > 1))
           AND a.id NOT IN (SELECT artist_id FROM artist_credit_name WHERE artist_credit_id IN (
             SELECT display_artist_credit_id FROM recording
             WHERE display_artist_credit_id IS NOT NULL
             UNION SELECT display_artist_credit_id FROM release
             WHERE display_artist_credit_id IS NOT NULL
             UNION SELECT display_artist_credit_id FROM track_appearance
             WHERE display_artist_credit_id IS NOT NULL))
           AND {eid} NOT IN (SELECT entity_id FROM {p}entity_origin_memory)
           AND {eid} NOT IN (SELECT entity_id FROM {p}entity_emptied_memory)
           AND {eid} NOT IN (SELECT entity_id FROM {p}entity_successor
             UNION SELECT successor_id FROM {p}entity_successor)
           AND a.public_id NOT IN (SELECT context_ref FROM observation_listen
             WHERE context_kind = 'artist' AND context_ref IS NOT NULL);",
    ))?;
    let keep = if has_hub {
        referenced_artist_uuids_in(db, "hub")?
    } else {
        Vec::new()
    };
    exclude_kept_artists(
        db,
        "temp.pruned_artist",
        "",
        &format!("{p}curation_decision"),
        &keep,
    )?;
    db.execute_batch(
        "CREATE TEMP TABLE pruned_artist_credit (id INTEGER PRIMARY KEY);
         INSERT INTO temp.pruned_artist_credit (id) SELECT DISTINCT artist_credit_id
         FROM artist_credit_name WHERE artist_id IN (SELECT id FROM temp.pruned_artist);",
    )?;
    for (label, from) in [
        ("library.entity pruned", "temp.pruned_artist"),
        ("library.artist pruned", "temp.pruned_artist"),
        ("library.artist_credit pruned", "temp.pruned_artist_credit"),
        (
            "library.artist_credit_name pruned",
            "artist_credit_name WHERE artist_credit_id IN \
             (SELECT id FROM temp.pruned_artist_credit)",
        ),
    ] {
        report.count(db, label, from)?;
    }
    Ok(())
}

fn domain_is_ours_by_kind() -> &'static BTreeMap<&'static str, bool> {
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

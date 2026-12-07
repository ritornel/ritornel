//! Independent read projections from the last v0.1 layout to the current library.

use std::collections::{BTreeSet, HashMap};

use ritornel_migrate::library_db::IN_PLACE;
use ritornel_store::{Id, migrate};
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

/// Columns compared as public UUIDs, by v0.2 table, with the v0.1 table their old ID names.
/// `None`: the v0.1 projection already gives the UUID. Every foreign key to the catalog in a
/// compared table must be here (`uncompared_catalog_keys`), so one that both tools forgot fails.
const UUIDS: &[(&str, &str, Option<&str>)] = &[
    ("entity", "id", None),
    ("entity_origin_memory", "entity_id", None),
    ("entity_emptied_memory", "entity_id", None),
    ("source_item", "current_recording_id", None),
    ("artist_key", "artist_id", Some("artist")),
    ("artist_image", "artist_id", Some("artist")),
    ("placement", "recording_id", Some("recording")),
    ("placement", "track_id", Some("track_appearance")),
    ("placement", "release_id", Some("release")),
    ("placement", "release_group_id", Some("release_group")),
    ("history_adjustment", "recording_id", Some("recording")),
    ("history_adjustment", "track_id", Some("track_appearance")),
    ("listener_rating", "recording_id", Some("recording")),
    ("device_object", "track_id", Some("track_appearance")),
    ("sync_action", "track_id", Some("track_appearance")),
];

const CATALOG: &str = "'artist','recording','release_group','release','track','entity'";

const DISCARDS: &[(&str, &str)] = &[
    ("schema_migration", "version name checksum applied_at_ms"),
    ("library_command", "id"), // Only the receipt rowid retires. Its command UUID survives.
    // These repeat the revision and the listen payload; the importer refuses any disagreement.
    ("library_command", "method created_at_ms"),
    (
        "observation_listen",
        "played_on_server_id actor_session_pid queued_appearance_id audio_asset_id
        source_revision_no copy_kind ended_at_utc_ms started_mono_ms ended_mono_ms boot_id
        start_reason start_position_ms end_position_ms max_position_ms track_duration_ms
        ms_played heard_ranges_json heard_ranges_approximate seek_count pause_count end_reason
        context_kind context_ref shuffle device_kind via",
    ),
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
];

/// v0.1 fields only the rebuilt projections read. Stage 2 compares those after first start.
const REBUILT: &[(&str, &str)] = &[
    (
        "artist",
        "canonical_id display_name display_sort_name match_name",
    ),
    ("artist_credit", "id display_text rev"),
    (
        "artist_credit_name",
        "id artist_credit_id position artist_id credited_name join_phrase rev",
    ),
    ("recording", "display_title display_artist_credit_id"),
    (
        "release_group",
        "display_release_id display_primary_type display_secondary_types_json
        display_first_date display_first_year",
    ),
    (
        "release",
        "canonical_id display_title display_artist_credit_id display_date display_year
        display_picture_id",
    ),
    (
        "track_appearance",
        "recording_id canonical_id display_title display_artist_credit_id display_disc_number
        display_track_number display_duration_ms display_added_at_ms",
    ),
    ("search_text", "title artist album"),
    (
        "play_event",
        "id public_id listener_id recording_id appearance_id source_item_id event_at_utc_ms
        time_anchor clock_basis time_precision_ms zone_name zone_basis utc_offset_minutes
        local_date month_day local_hour local_dow calendar_basis not_before_ms not_after_ms
        evidence_class ms_played track_duration_ms outcome counts count_basis
        play_rule_version grouper_version excluded context_kind context_ref shuffle rev",
    ),
    (
        "play_event_observation",
        "id play_event_id observation_id role rev joined_by",
    ),
    (
        "play_event_album",
        "id heard_album_id play_event_id listener_id counted local_date event_at_utc_ms
        spelling rev",
    ),
    (
        "play_event_artist",
        "id heard_artist_id play_event_id listener_id counted local_date event_at_utc_ms
        spelling rev",
    ),
    (
        "heard_artist",
        "id artist_id name_key name library_artist_id rev",
    ),
    (
        "heard_album",
        "id release_group_id heard_artist_id name_key name library_group_id rev",
    ),
];

/// The catalog IDs in each kind of `curation_decision.record`, by JSON pointer. Each member of
/// an array there is one.
const DECISION_CATALOG_IDS: &[(&str, &[&str])] = &[
    ("confirm", &["/joins/releases", "/joins/groups"]),
    ("metadata_edit", &["/entityId"]),
    ("exclude", &["/recordingId"]),
    ("entity_merge", &["/fromEntityId", "/toEntityId"]),
    ("release_group_choice", &["/releaseId", "/releaseGroupId"]),
    ("group_presentation", &["/releaseGroupId"]),
    (
        "group_preferred_release",
        &["/releaseId", "/releaseGroupId"],
    ),
];

/// `decision_record(kind, record)`: the record with each catalog ID replaced by the public UUID
/// that `entities` (ID, hex UUID) gives it on this side, and the UUIDs of each array sorted. An
/// ID of the wrong type or naming no entity becomes `{"invalid": <ID>, "side": <side>}`, which
/// matches nothing; only `confirm`'s joins may be null.
fn register_decision_record(db: &Connection, entities: &str, side: &'static str) -> Result<()> {
    let uuids: HashMap<i64, String> = db
        .prepare(entities)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let resolve = move |id: &Value| match id.as_i64().and_then(|n| uuids.get(&n)) {
        Some(uuid) => Value::String(uuid.clone()),
        None => serde_json::json!({ "invalid": id, "side": side }),
    };
    db.create_scalar_function("decision_record", 2, function_flags(), move |ctx| {
        let record = ctx.get_raw(1).as_str()?;
        let kind = ctx.get_raw(0).as_str()?;
        let Some((_, pointers)) = DECISION_CATALOG_IDS.iter().find(|(k, _)| *k == kind) else {
            return Ok(record.to_owned());
        };
        let mut value: Value = serde_json::from_str(record)
            .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
        for pointer in *pointers {
            let joins = pointer.starts_with("/joins/");
            match value.pointer_mut(pointer) {
                None => {}
                Some(Value::Null) if joins => {}
                Some(Value::Array(items)) if joins => {
                    let mut resolved: Vec<Value> = items.iter().map(&resolve).collect();
                    resolved.sort_by_key(Value::to_string);
                    *items = resolved;
                }
                Some(id) => *id = resolve(id),
            }
        }
        Ok(value.to_string())
    })?;
    Ok(())
}

fn identity_helpers(db: &Connection) -> Result<()> {
    let rows = ENTITIES
        .iter()
        .map(|(table, kind, tag)| {
            let redirect = if *tag == 3 { "NULL" } else { "redirect_to_id" };
            format!(
                "SELECT '{kind}' AS kind,'{table}' AS old_kind,id AS old_id,
            id*8+{tag} AS entity_id,{redirect} AS old_redirect,{redirect}*8+{tag} AS redirect_id,
            public_id AS public_uuid,rev FROM {table}"
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    db.execute_batch(&format!(
        "CREATE TEMP VIEW catalog_entities AS {rows};
        CREATE TEMP VIEW expected_entity AS SELECT public_uuid AS id,kind,public_uuid,rev
            FROM catalog_entities;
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
            insert.execute(params![
                id("item"),
                id("recording"),
                id("appearance"),
                id("release"),
                id("group"),
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?
            ])?;
        }
    }
    db.execute_batch(include_str!("projections/membership.sql"))?;
    db.execute_batch(include_str!("projections/curation.sql"))?;
    Ok(())
}

fn skips(hub: bool) -> String {
    if !hub {
        return "(SELECT NULL AS id,NULL AS target_id,NULL AS action_uuid,NULL AS sync_object_id,
            NULL AS signature,NULL AS updated_at_ms,NULL AS rev WHERE 0)"
            .into();
    }
    "(SELECT row_number() OVER (ORDER BY c.target_pid,c.action_pid) AS id,t.id AS target_id,
        c.action_pid AS action_uuid,c.sync_object_id,c.signature,c.updated_at_ms,m.rev
    FROM hub.sync_choice c JOIN sync_target t ON t.public_id=c.target_pid
    CROSS JOIN library_meta m WHERE c.choice='skip')"
        .into()
}

fn function_flags() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_DIRECTONLY
}

/// `across_albums`: whether an identity decision's evidence placed a file across albums.
/// `ordered_claims`: a claim collection has no ordering, so keep each member's type, content and
/// multiplicity.
pub(super) fn register_comparison_functions(db: &Connection) -> rusqlite::Result<()> {
    crate::records::register_reader(db, function_flags())?;
    db.create_scalar_function("across_albums", 1, function_flags(), |ctx| {
        let value: Value = serde_json::from_str(&ctx.get::<String>(0)?)
            .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
        Ok(value.get("across_albums").is_some_and(|v| !v.is_null()))
    })?;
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
        _ => table,
    }
}

/// Tables whose v0.1 side is an `expected_` view already in the v0.2 layout.
const EXPECTED: &[&str] = &[
    "device_read",
    "source",
    "sidecar",
    "source_item_facts",
    "history_observation",
    "history_observation_raw",
    "history_adjustment",
    "history_adjustment_target",
    "import_run_stream",
    "entity",
    "entity_origin_memory",
    "entity_emptied_memory",
    "curation_decision",
];

fn legacy_column<'a>(table: &str, col: &'a str) -> &'a str {
    match (table, col) {
        (_, "public_uuid") => "public_id",
        (_, "library_uuid") => "library_id",
        ("history_ingest_conflict", "received_at_ms") => "received_at_utc_ms",
        (_, "device_id") => "target_id",
        (_, "device_object_id") => "sync_object_id",
        (_, "track_id") if table != "placement" => "appearance_id",
        (_, "image_id") => "picture_id",
        (_, "external_key") => "source_key",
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

/// The `SELECT` for `table` in the v0.2 column order: from v0.1 when `legacy`, else from v0.2.
pub(super) fn projection(
    table: &str,
    layout: &mut Layout,
    legacy: bool,
    hub: bool,
) -> Result<String> {
    let current = table;
    let table = if legacy { legacy_table(table) } else { table };
    let credit = |id: &str| {
        format!(
            "(SELECT json_group_array(json_array(n.position,n.artist_id,
        n.credited_name,n.join_phrase) ORDER BY n.position) FROM artist_credit_name n
        WHERE n.artist_credit_id=t.{id})"
        )
    };
    let mut columns = Vec::new();
    for (i, name) in layout.columns.iter().enumerate() {
        let uuid = UUIDS
            .iter()
            .find(|(t, c, _)| *t == current && c == name)
            .map(|(_, _, parent)| *parent);
        let col = if legacy && !EXPECTED.contains(&table) {
            legacy_column(table, name)
        } else {
            name
        };
        let expression = match (table, col) {
            ("curation_decision", "record") => "decision_record(t.kind,t.record)".into(),
            (_, _) if !legacy && uuid.is_some() => {
                format!("(SELECT public_uuid FROM entity WHERE id=t.{col})")
            }
            ("listener", "zone_periods_json") if !legacy => {
                "canonical_record(t.zone_periods_json)".into()
            }
            ("history_observation", "record") if !legacy => {
                "CASE WHEN t.kind IN ('capture','correction') THEN t.record
                 ELSE canonical_record(t.record) END"
                    .into()
            }
            (_, "content_zstd" | "raw_zstd" | "body_zstd" | "payload_zstd") if !legacy => {
                format!("zstd_decompress(t.{col})")
            }
            ("source_item_facts", "claims_json") => "ordered_claims(t.claims_json)".into(),
            ("artist_credit", "id") | ("artist_credit_name", "artist_credit_id") if !legacy => {
                credit(col)
            }
            ("artist_credit_name", "id") if !legacy => {
                let parent = layout
                    .columns
                    .iter()
                    .position(|c| c == "artist_credit_id")
                    .ok_or("missing credit ID")?;
                layout.key = vec![parent, i];
                "t.position".into()
            }
            (_, "display_artist_credit_id") if !legacy => {
                format!("iif(t.{col} IS NULL,NULL,{})", credit(col))
            }
            (_, _) if !legacy => format!("t.{col}"),
            ("library_meta", "derived_schema_version") => {
                MIGRATED_DERIVED_SCHEMA_VERSION.to_string()
            }
            ("library_meta", "normalizer_version") => {
                "coalesce((SELECT normalizer_version(value_json)
                 FROM library_setting WHERE key='identity.versions'),3)"
                    .into()
            }
            ("listener", "zone_periods_json") => {
                "canonical_record((SELECT json_group_array(json_object(
                    'zone', z.zone_name, 'fromMs', z.valid_from_ms, 'toMs', z.valid_to_ms
                 ) ORDER BY z.valid_from_ms IS NOT NULL, z.valid_from_ms, z.zone_name, z.id)
                 FROM listener_zone_period z WHERE z.listener_id=t.id))"
                    .into()
            }
            ("history_endpoint", "cursor_json") => {
                "(SELECT c.cursor_json FROM history_cursor c WHERE c.endpoint_id=t.id)".into()
            }
            ("history_endpoint", "cursor_updated_at_ms") => {
                "(SELECT c.updated_at_ms FROM history_cursor c WHERE c.endpoint_id=t.id)".into()
            }
            ("import_run", "state") => "coalesce((SELECT e.state FROM import_run_event e
                  WHERE e.run_id=t.id ORDER BY e.id DESC LIMIT 1),'applied')"
                .into(),
            ("import_run", "applied_at_ms") => "coalesce((SELECT e.at_ms FROM import_run_event e
                  WHERE e.run_id=t.id AND e.state='applied' ORDER BY e.id ASC LIMIT 1),
                  t.created_at_ms)"
                .into(),
            ("import_run", "undone_at_ms") => {
                "(SELECT CASE WHEN e.state='undone' THEN e.at_ms END FROM import_run_event e
                  WHERE e.run_id=t.id ORDER BY e.id DESC LIMIT 1)"
                    .into()
            }
            ("picture", "dominant_color") => "NULL".into(),
            ("sync_object", "replaces_object_id") => {
                "(SELECT old_object FROM replacements WHERE new_object=t.id)".into()
            }
            ("sync_action", "object_key") => {
                "CASE WHEN t.id NOT IN (SELECT action FROM mtp_placeholders)
                 THEN t.object_key END"
                    .into()
            }
            ("device_counter_snapshot", "read_id") => "CASE WHEN t.read_id IS NOT NULL THEN
                 t.read_id+(SELECT coalesce(max(id),0) FROM expected_device_read WHERE kind='log')
                 END"
            .into(),
            ("history_observation", "record") => {
                "legacy_record(t.kind,t.payload_json,t.fields)".into()
            }
            ("history_observation", "host_zone") => {
                "CASE WHEN t.kind='device_log' THEN log_host_zone(t.payload_json) END".into()
            }
            ("lookup_response", "body_zstd") => "CAST(t.body AS BLOB)".into(),
            ("source_item_revision", "payload_zstd") => "CAST(t.payload_json AS BLOB)".into(),
            (
                "source_item_revision",
                "container" | "scan_error_kind" | "scan_error_message" | "opus_output_gain_q8",
            ) => {
                let path = match col {
                    "container" => "/container",
                    "scan_error_kind" => "/error/kind",
                    "scan_error_message" => "/error/message",
                    _ => "/audio/opus_output_gain_q8",
                };
                format!("revision_scalar(t.payload_json,'{path}')")
            }
            ("artist_picture", "folder_id") => {
                "(SELECT id FROM folder_ids WHERE role='pictures' AND old_id=t.folder_id)".into()
            }
            ("source_item", "current_recording_id") => {
                "(SELECT c.public_id FROM assignment a JOIN recording r ON r.id=a.recording_id
                JOIN recording c ON c.id=r.canonical_id
                WHERE a.source_item_id=t.id AND a.superseded_at_ms IS NULL)"
                    .into()
            }
            ("sync_object", "last_observed_at_ms") => {
                "(SELECT observed_at_ms FROM device_counter_observed WHERE sync_object_id=t.id)"
                    .into()
            }
            ("sync_target", "ejected_at_ms") => if hub { "e.ejected_at_ms" } else { "NULL" }.into(),
            ("sync_target", "rev") if hub => {
                "iif(e.ejected_at_ms IS NOT NULL,(SELECT rev FROM library_meta),t.rev)".into()
            }
            ("library_meta", "history_rebuild_pending") => "0".into(),
            ("library_meta", "history_input_revision" | "catalog_revision") => "t.rev".into(),
            ("library_meta", "projected_catalog_revision") => {
                "iif(EXISTS(SELECT 1 FROM library_setting WHERE key='identity.resolution_pending')
                OR EXISTS(SELECT 1 FROM source_item WHERE item_kind='file' AND current_revision_id
                IS NOT NULL),0,t.rev)"
                    .into()
            }
            _ => match uuid.flatten() {
                Some(parent) => format!("(SELECT public_id FROM {parent} WHERE id=t.{col})"),
                None => format!("t.{col}"),
            },
        };
        columns.push(expression);
    }
    if !legacy {
        return Ok(format!("SELECT {} FROM {table} t", columns.join(", ")));
    }
    let from = match table {
        "library_revision" => "(SELECT r.rev,r.method,r.client_kind AS actor_kind,
            r.client_session_pid AS actor_session_uuid,r.committed_at_ms,
            coalesce(c.command_id,r.command_id) AS command_uuid,c.request_fingerprint,
            c.result_json,coalesce(c.rev,0) AS catalog_revision
            FROM library_revision r LEFT JOIN library_command c ON c.rev=r.rev)"
            .into(),
        "placement" => PLACEMENT.into(),
        "device_skip_choice" => skips(hub),
        _ if EXPECTED.contains(&table) => format!("expected_{table}"),
        _ => table.into(),
    };
    let tail = match table {
        "sync_target" if hub => " LEFT JOIN hub.sync_eject e ON e.target_pid=t.public_id".into(),
        "library_setting" => format!(" WHERE t.key NOT IN ('{}')", RETIRED_SETTINGS.join("','")),
        _ => String::new(),
    };
    Ok(format!("SELECT {} FROM {from} t{tail}", columns.join(", ")))
}

/// The catalog foreign keys of the tables stage 1 compares that `uuids` leaves out.
fn uncompared_catalog_keys(
    reference: &Connection,
    tables: &Tables,
    uuids: &[(&str, &str, Option<&str>)],
) -> Result<BTreeSet<(String, String)>> {
    let sql = format!(
        "SELECT m.name,f.\"from\" FROM sqlite_schema m JOIN pragma_foreign_key_list(m.name) f
        WHERE m.type='table' AND f.\"table\" IN ({CATALOG})"
    );
    let keys = reference
        .prepare(&sql)?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    Ok(keys
        .into_iter()
        .filter(|(table, col)| {
            tables.get(table).is_some_and(|t| t.kept(table))
                && !uuids.iter().any(|(t, c, _)| t == table && c == col)
        })
        .collect())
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
    if version != 13 {
        return Err(format!("library.db is at v0.1 schema {version}; only 13 is compared").into());
    }
    let mut old = crate::database::scratch()?;
    input.attach(&old, "legacy")?;
    if let Some(server) = server {
        server.attach(&old, "hub")?;
    }
    let coverage = Coverage::start(&mut old, "legacy")?;
    crate::records::register_legacy(&old, function_flags())?;
    old.create_scalar_function("normalizer_version", 1, function_flags(), |ctx| {
        let map: serde_json::Map<String, Value> = serde_json::from_str(&ctx.get::<String>(0)?)
            .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
        match map.get("normalizer") {
            None | Some(Value::Null) => Ok(3),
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
    identity_helpers(&old)?;
    register_decision_record(
        &old,
        "SELECT entity_id,hex(public_uuid) FROM catalog_entities",
        "v1",
    )?;
    register_decision_record(target, "SELECT id,hex(public_uuid) FROM entity", "v2")?;
    old.execute_batch(include_str!("projections/facts.sql"))?;
    for key in RETIRED_SETTINGS {
        report.count(
            &old,
            &format!("library.library_setting retired {key}"),
            &format!("library_setting WHERE key='{key}'"),
        )?;
    }
    old.execute_batch(include_str!("projections/devices.sql"))?;
    old.execute_batch(include_str!("projections/sources.sql"))?;
    old.execute_batch(include_str!("projections/history.sql"))?;
    old.execute_batch("PRAGMA query_only=ON")?;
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
    let uncompared = uncompared_catalog_keys(reference, tables, UUIDS)?;
    report.checks.insert(
        "library catalog foreign keys compared by UUID".into(),
        uncompared.is_empty(),
    );
    for (table, col) in uncompared {
        let name = format!("library.{table}.{col} compared by UUID");
        report.checks.insert(name, false);
    }
    for (table, _) in tables
        .iter()
        .filter(|(name, rule)| rule.kept(name) && *name != "schema_migration")
    {
        let mut layout = Layout::new(reference, table)?;
        let expected = projection(table, &mut layout, true, server.is_some())?;
        let actual = projection(table, &mut layout, false, false)?;
        report.compare(
            format!("library.{table}"),
            (&old, &expected),
            (target, &actual),
            &layout.key,
        )?;
    }
    let discards: Vec<_> = DISCARDS.iter().chain(REBUILT).copied().collect();
    coverage.finish(&old, "library", &discards, report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_keys_left_out_of_uuids_are_named() -> Result<()> {
        let reference = crate::Database::Library.reference()?;
        let manifest = crate::manifest()?;
        let tables = manifest.get("library").ok_or("missing table manifest")?;
        assert!(uncompared_catalog_keys(&reference, tables, UUIDS)?.is_empty());
        let fewer: Vec<_> = UUIDS
            .iter()
            .copied()
            .filter(|(table, _, _)| *table != "device_object")
            .collect();
        let missing = uncompared_catalog_keys(&reference, tables, &fewer)?;
        let expected = BTreeSet::from([("device_object".into(), "track_id".into())]);
        assert_eq!(missing, expected);
        Ok(())
    }
}

//! The frozen in-place migrations are the v0.1 reference for library projections.
//! Run them on a private snapshot, then compare the remaining changes independently.

use ritornel_migrate::library_db::{IN_PLACE, in_place};
use rusqlite::{Connection, MAIN_DB, backup::NO_PROGRESS};

use crate::{Input, Layout, Report, Result, Tables};

const PLACEMENT: &str = "(SELECT a.source_item_id, a.recording_id, a.appearance_id AS track_id,
    d.method, d.actor_kind <> 'resolver' AS by_user, d.needs_review,
    across_albums(d.evidence_json) AS across_albums, a.rev
    FROM assignment a JOIN identity_decision d ON d.id=a.decision_id
    WHERE a.superseded_at_ms IS NULL)";

const SKIPS: &str = "(SELECT * FROM device_skip_choice UNION ALL
    SELECT (SELECT coalesce(max(id),0) FROM device_skip_choice) +
           row_number() OVER (ORDER BY c.target_pid, c.action_pid),
           t.id, c.action_pid, c.sync_object_id, c.signature, c.updated_at_ms, m.rev
    FROM hub.sync_choice c JOIN sync_target t ON t.public_id=c.target_pid
    CROSS JOIN library_meta m WHERE c.choice='skip')";

pub(super) fn projection(table: &str, layout: &mut Layout, old: bool, hub: bool) -> String {
    // Internal credit IDs can change. Replace the ID everywhere with its ordered members.
    let credit = |id: &str| {
        format!(
        "(SELECT json_group_array(json_array(n.position,n.artist_id,n.credited_name,n.join_phrase)
          ORDER BY n.position) FROM artist_credit_name n WHERE n.artist_credit_id=t.{id})")
    };
    let mut columns = layout.columns.clone();
    for (i, col) in columns.iter_mut().enumerate() {
        match (table, col.as_str()) {
            ("artist_credit", "id") => *col = credit(col),
            ("artist_credit_name", "id") => {
                *col = "t.position".into();
                layout.key = vec![i, 1];
            }
            ("artist_credit_name", "artist_credit_id") => *col = credit(col),
            (_, "display_artist_credit_id") => {
                *col = format!("CASE WHEN t.{col} IS NOT NULL THEN {} END", credit(col))
            }
            ("sync_target", "ejected_at_ms") if old && hub => {
                *col = "coalesce(t.ejected_at_ms,e.ejected_at_ms)".into()
            }
            ("sync_target", "rev") if old && hub => {
                *col = "CASE WHEN t.ejected_at_ms IS NULL
                AND e.ejected_at_ms IS NOT NULL THEN (SELECT rev FROM library_meta)
                ELSE t.rev END"
                    .into()
            }
            _ => *col = format!("t.{col}"),
        }
    }
    let from = match (table, old) {
        ("placement", true) => PLACEMENT,
        ("device_skip_choice", true) if hub => SKIPS,
        _ => table,
    };
    let join = if table == "sync_target" && old && hub {
        " LEFT JOIN hub.sync_eject e ON e.target_pid=t.public_id"
    } else {
        ""
    };
    format!("SELECT {} FROM {from} t{join}", columns.join(", "))
}

pub(crate) fn compare(
    source: &Connection,
    server: Option<&Input>,
    target: &Connection,
    reference: &Connection,
    tables: &Tables,
    report: &mut Report,
) -> Result<()> {
    let scratch = tempfile::NamedTempFile::new()?;
    source.backup(MAIN_DB, scratch.path(), NO_PROGRESS)?;
    let mut old = Connection::open(scratch.path())?;
    old.pragma_update(None, "journal_mode", "DELETE")?;
    // Only the private copy is writable. It holds data through the last frozen migration.
    in_place(&mut old, IN_PLACE.len()).map_err(|_| "cannot normalize v0.1 library schema")?;
    old.create_scalar_function(
        "across_albums",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
        |ctx| {
            let value: serde_json::Value = serde_json::from_str(&ctx.get::<String>(0)?)
                .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
            Ok(value.get("across_albums").is_some_and(|v| !v.is_null()))
        },
    )?;
    old.execute_batch("PRAGMA query_only=ON")?;
    if let Some(server) = server {
        server.attach(&old)?;
        let ok: bool = old.query_row(
            "SELECT NOT EXISTS (
            SELECT 1 FROM hub.sync_choice c LEFT JOIN sync_target t ON t.public_id=c.target_pid
            WHERE c.choice='skip' AND t.id IS NULL
            UNION ALL SELECT 1 FROM hub.sync_eject e LEFT JOIN sync_target t
            ON t.public_id=e.target_pid WHERE t.id IS NULL OR t.ejected_at_ms <> e.ejected_at_ms)",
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
        "library.identity_decision dropped",
        "identity_decision",
    )?;
    report.count(
        source,
        "library.schema_migration replaced",
        "schema_migration",
    )?;
    // These projections and decisions disappear while bringing an earlier snapshot forward.
    let mut retired = source.prepare(
        "SELECT name FROM sqlite_schema WHERE type='table'
        AND name IN ('answer','answer_rule','answer_rule_item','answer_dependency','answer_join',
            'answer_redirect','answer_value','metadata_edit','identity_exclusion',
            'alias_observation','metadata_source','metadata_claim','identifier_claim','proposal',
            'proposal_item',
            'proposal_candidate','proposal_evidence','evidence_claim','evidence_disc',
            'evidence_disc_item','device_counter_observed')",
    )?;
    for table in retired.query_map([], |row| row.get::<_, String>(0))? {
        let table = table?;
        report.count(source, &format!("library.{table} retired"), &table)?;
    }
    let has_entity: bool = source.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='entity' AND type='table')",
        [],
        |r| r.get(0),
    )?;
    for table in tables.keys().filter(|t| *t != "schema_migration") {
        let mut layout = Layout::new(reference, table)?;
        let (db, expected) = if table == "entity" && !has_entity {
            let rows = [
                ("artist", "artist", 1),
                ("recording", "recording", 2),
                ("release_group", "release_group", 3),
                ("release", "release", 4),
                ("track_appearance", "track", 5),
            ]
            .map(|(from, kind, tag)| {
                format!("SELECT id*8+{tag}, '{kind}', public_id, rev FROM {from}")
            });
            (source, rows.join(" UNION ALL "))
        } else {
            (&old, projection(table, &mut layout, true, server.is_some()))
        };
        let actual = projection(table, &mut layout, false, false);
        report.compare(
            format!("library.{table}"),
            (db, &expected),
            (target, &actual),
            &layout.key,
        )?;
    }
    Ok(())
}

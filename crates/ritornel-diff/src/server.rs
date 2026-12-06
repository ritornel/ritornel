//! Project old server rows into the target column order. Unlisted columns keep their names.

use rusqlite::Connection;

use crate::{Layout, Report, Result, Tables};

fn column(table: &str, col: &str) -> String {
    match (table, col) {
        ("session", "is_local_owner") => {
            "id IS (SELECT CAST(value_json AS INTEGER)
            FROM server_setting WHERE key='local_credential_session_id')"
        }
        ("observation_outbox", "id") => "l.id",
        ("observation_outbox", "attempts") => "coalesce(o.attempts, 0)",
        ("observation_outbox", "queued_at_ms") => "o.created_at_ms",
        ("observation_outbox", "output_name" | "platform") => "NULL",
        (_, "actor_kind") => "subject_kind",
        (_, "server_uuid") => "server_id",
        (_, "library_uuid") => "library_id",
        (_, "service_account_uuid") => "account_pid",
        (_, "hub_server_uuid") => "hub_server_id",
        (_, "command_uuid") => "command_id",
        (_, "claimed_boot_uuid") => "claimed_boot_id",
        (_, "boot_uuid") => "boot_id",
        (_, "listen_uuid") => "listen_id",
        (_, "continues_listen_uuid") => "continues_listen_id",
        (_, "public_uuid") => "public_id",
        (_, "error") => "error_json",
        (_, "hardware_kind") => "device_kind",
        (_, "context_uuid") => "context_ref",
        (_, "started_at_ms" | "ended_at_ms") if table == "observation_outbox" => {
            return col.replace("_at_ms", "_at_utc_ms");
        }
        (_, name) if name.starts_with("secret_") => name.trim_start_matches("secret_"),
        (_, name) if name.ends_with("_uuid") => return name.replace("_uuid", "_pid"),
        _ => col,
    }
    .into()
}

fn source(table: &str, layout: &Layout) -> String {
    let from = match table {
        "server_setting" => "server_setting WHERE key <> 'local_credential_session_id'",
        "observation_outbox" => {
            "listen_staging l LEFT JOIN outbox o
            ON o.dedupe_key=l.listen_id AND o.kind='history.ingest'"
        }
        // SQLite allocates new rowids after the last explicitly copied one.
        "root" => {
            return layout.select(
                "(SELECT id, 'library' AS kind, name, NULL AS root_uuid,
            abs_path, created_at_ms, created_at_ms AS updated_at_ms FROM root UNION ALL
            SELECT (SELECT coalesce(max(id),0) FROM root) + row_number() OVER (ORDER BY id),
            'sync', NULL, root_pid, path, created_at_ms, updated_at_ms FROM sync_root)",
            );
        }
        "transcode_entry" => {
            return layout.select(
                "(SELECT id, cache_key, 1 AS present, codec,
            size_bytes, file_hash, sampled_hash, created_at_ms, last_used_at_ms
            FROM transcode_entry UNION ALL
            SELECT (SELECT coalesce(max(id),0) FROM transcode_entry) +
            row_number() OVER (ORDER BY id), cache_key, 0, NULL, size_bytes, NULL, NULL, NULL, 0
            FROM transcode_size_hint WHERE cache_key NOT IN
            (SELECT cache_key FROM transcode_entry))",
            );
        }
        _ => table,
    };
    let columns = layout
        .columns
        .iter()
        .map(|c| column(table, c))
        .collect::<Vec<_>>();
    format!("SELECT {} FROM {from}", columns.join(", "))
}

pub(crate) fn compare(
    old: &mut Connection,
    new: &Connection,
    reference: &Connection,
    tables: &Tables,
    report: &mut Report,
) -> Result<()> {
    let coverage = crate::coverage::Coverage::start(old, "main")?;
    for name in tables.keys().filter(|t| *t != "schema_migration") {
        let layout = Layout::new(reference, name)?;
        report.compare(
            format!("server.{name}"),
            (old, &source(name, &layout)),
            (new, &layout.select(name)),
            &layout.key,
        )?;
    }
    for (label, from) in [
        ("sync_choice dropped", "sync_choice WHERE choice <> 'skip'"),
        (
            "sync_choice to library",
            "sync_choice WHERE choice = 'skip'",
        ),
        ("sync_eject to library", "sync_eject"),
        ("outbox to observation_outbox", "outbox"),
        (
            "transcode_size_hint dropped",
            "transcode_size_hint WHERE cache_key IN (SELECT cache_key FROM transcode_entry)",
        ),
        (
            "server_setting owner pointer",
            "server_setting WHERE key='local_credential_session_id'",
        ),
    ] {
        report.count(old, &format!("server.{label}"), from)?;
    }
    let skips = old.query_row(
        "SELECT count(*) FROM sync_choice WHERE choice='skip'",
        [],
        |r| r.get(0),
    )?;
    coverage.transferred(
        "sync_choice",
        "target_pid action_pid sync_object_id signature updated_at_ms",
        "library.device_skip_choice",
        skips,
        report,
    )?;
    let ejects = old.query_row("SELECT count(*) FROM sync_eject", [], |r| r.get(0))?;
    coverage.transferred(
        "sync_eject",
        "target_pid ejected_at_ms",
        "library.sync_target",
        ejects,
        report,
    )?;
    for (name, from) in [
        (
            "job terminal",
            "job WHERE state IN ('queued','running','cancelling')",
        ),
        ("sync_eject_open empty", "sync_eject_open"),
    ] {
        let sql = format!("SELECT NOT EXISTS (SELECT 1 FROM {from})");
        report.checks.insert(
            format!("server.{name}"),
            old.query_row(&sql, [], |r| r.get(0))?,
        );
    }
    let unpaired: i64 = old.query_row(
        "SELECT (SELECT count(*) FROM outbox o
         LEFT JOIN listen_staging l ON l.listen_id=o.dedupe_key
         WHERE l.ended_at_utc_ms IS NULL OR o.kind <> 'history.ingest')
         + (SELECT count(*) FROM listen_staging l WHERE ended_at_utc_ms IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM outbox WHERE dedupe_key=l.listen_id))",
        [],
        |r| r.get(0),
    )?;
    report
        .checks
        .insert("server.outbox paired".into(), unpaired == 0);
    let discards = &[
        ("schema_migration", "version name checksum applied_at_ms"),
        ("outbox", "id"),
        ("session", "kind"),
        (
            "transcode_pin",
            "boot_id created_at_ms entry_id id owner_kind pin_id",
        ),
        (
            "sync_plan",
            "basis fits id inputs_hash library_revision made_at_ms summary_json target_pid",
        ),
        (
            "sync_plan_action",
            "action_pid album_pid appearance_pid bytes detail_json exact id kind
            object_key ordinal plan_id projection_key reason rule_pid",
        ),
        ("sync_eject_open", "command_id target_pid"),
        (
            "sync_target_cache",
            "room_json target_pid updated_at_ms wanted_json",
        ),
    ];
    // The server has one accepted v0.1 layout. Even discarded fields must exist.
    for &(table, cols) in discards {
        coverage.require_fields(table, cols)?;
    }
    coverage.require_fields("sqlite_sequence", "name seq")?;
    coverage.finish(old, "server", discards, report)
}

//! `ritornel-server outbox`: local escape hatch to inspect, export, retry, or
//! discard listens waiting in `server.db`'s delivery outbox (including rows
//! quarantined after a restored or rejecting hub refused them).
//!
//! Takes the data directory's lock, as `serve` does, so it never races a
//! running server on `server.db`. What it writes of a listen is named as the
//! stored [`ListenRecord`](ritornel_engine::ListenRecord) names it, with
//! prefixed IDs, and a field with no value is left out.

use std::io::Write;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use ritornel_contract::{ObservationId, TrackId};
use ritornel_engine::Id;
use ritornel_playback::{
    OutboxListen, OutboxSelection, discard_outbox_listens, outbox_listens, retry_outbox_listens,
};
use serde::Serialize;

use crate::data_dir::open_existing;
use crate::{Env, Error};

/// The arguments of `ritornel-server outbox`.
#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct OutboxArgs {
    #[command(subcommand)]
    command: OutboxCommand,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum OutboxCommand {
    /// List undelivered listens in the outbox.
    List(ListArgs),
    /// Write undelivered listens as JSON Lines to standard output.
    Export(ExportArgs),
    /// Remove selected listens from the outbox without delivering them.
    Discard(MutateArgs),
    /// Clear quarantine/backoff on selected listens so the next run retries them.
    Retry(MutateArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
struct ListArgs {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    quarantined: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
struct ExportArgs {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    quarantined: bool,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
struct MutateArgs {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    quarantined: bool,
    #[arg(long)]
    all: bool,
    #[arg(long)]
    json: bool,
    #[arg(value_name = "OBSERVATION_ID")]
    ids: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListedRow<'a> {
    row_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    observation_id: Option<ObservationId>,
    status: &'static str,
    attempts: i64,
    created_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_attempt_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    track_id: Option<TrackId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ended_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    played_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_error: Option<&'a str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportRow<'a> {
    observation_id: ObservationId,
    status: &'static str,
    attempts: i64,
    created_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<&'a str>,
    record: &'a ritornel_engine::ListenRecord,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MutationSummary {
    action: &'static str,
    affected: usize,
    observation_ids: Vec<ObservationId>,
}

fn selection_of(args: &MutateArgs) -> Result<OutboxSelection, Error> {
    let modes =
        usize::from(args.quarantined) + usize::from(args.all) + usize::from(!args.ids.is_empty());
    if modes == 0 {
        return Err(Error::Usage(
            "choose observation IDs, --quarantined, or --all; try `ritornel-server --help`",
        ));
    }
    if modes > 1 {
        return Err(Error::Usage(
            "choose only one of observation IDs, --quarantined, or --all",
        ));
    }
    if args.quarantined {
        return Ok(OutboxSelection::Quarantined);
    }
    if args.all {
        return Ok(OutboxSelection::All);
    }
    let mut ids = Vec::with_capacity(args.ids.len());
    for raw in &args.ids {
        // As the listing writes it, or as a bare UUID.
        let id = raw
            .parse::<ObservationId>()
            .map(Id::from)
            .or_else(|_| raw.parse::<Id>())
            .map_err(|_| {
                Error::Usage("each observation ID must be observation_<32 hex digits> or a UUID")
            })?;
        ids.push(id);
    }
    Ok(OutboxSelection::Ids(ids))
}

fn display_label(item: &OutboxListen) -> String {
    item.listen_id.map_or_else(
        || format!("row#{}", item.row_id),
        |id| ObservationId::from(id).to_string(),
    )
}

fn listed_row(item: &OutboxListen) -> ListedRow<'_> {
    let record = item.record.as_ref().ok();
    ListedRow {
        row_id: item.row_id,
        observation_id: item.listen_id.map(ObservationId::from),
        status: item.status.as_str(),
        attempts: item.attempts,
        created_at_ms: item.created_at_ms,
        next_attempt_at_ms: item.next_attempt_at_ms,
        last_error: item.last_error.as_deref(),
        track_id: record.map(|r| r.track_id),
        started_at_ms: record.map(|r| r.started_at_ms),
        ended_at_ms: record.map(|r| r.ended_at_ms),
        played_ms: record.map(|r| r.played_ms),
        end_reason: record.map(|r| r.end_reason.as_str()),
        record_error: item.record.as_ref().err().map(String::as_str),
    }
}

/// Runs `ritornel-server outbox ...`, writing results to `out` and per-row
/// diagnostics to `err`.
pub(crate) fn run(
    args: &OutboxArgs,
    env: Env<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Error> {
    match &args.command {
        OutboxCommand::List(list) => {
            let (_held, store) = open_existing(list.data_dir.as_deref(), env)?;
            let items = outbox_listens(&store, list.quarantined)?;
            if list.json {
                let rows: Vec<_> = items.iter().map(listed_row).collect();
                let encoded = serde_json::to_string_pretty(&rows)
                    .map_err(|error| Error::Output(std::io::Error::other(error)))?;
                writeln!(out, "{encoded}").map_err(Error::Output)?;
            } else if items.is_empty() {
                let label = if list.quarantined {
                    "no quarantined listens in the outbox"
                } else {
                    "the outbox is empty"
                };
                writeln!(out, "{label}").map_err(Error::Output)?;
            } else {
                for item in &items {
                    let id = display_label(item);
                    let status = item.status.as_str();
                    write!(out, "{id}  {status}  attempts={}", item.attempts)
                        .map_err(Error::Output)?;
                    match &item.record {
                        Ok(record) => write!(out, "  played_ms={}", record.played_ms),
                        Err(why) => write!(out, "  record_error={why}"),
                    }
                    .map_err(Error::Output)?;
                    if let Some(why) = &item.last_error {
                        write!(out, "  error={why}").map_err(Error::Output)?;
                    }
                    writeln!(out).map_err(Error::Output)?;
                }
            }
            Ok(())
        }
        OutboxCommand::Export(export) => {
            let (_held, store) = open_existing(export.data_dir.as_deref(), env)?;
            let items = outbox_listens(&store, export.quarantined)?;
            let mut skipped = 0usize;
            for item in &items {
                let (observation_id, record) = match (item.listen_id, item.record.as_ref()) {
                    (Some(id), Ok(record)) => (ObservationId::from(id), record),
                    (_, Err(why)) => {
                        skipped += 1;
                        let _ = writeln!(
                            err,
                            "ritornel-server: skipping corrupt outbox listen {}: {why}",
                            display_label(item)
                        );
                        continue;
                    }
                    (None, Ok(_)) => {
                        skipped += 1;
                        let _ = writeln!(
                            err,
                            "ritornel-server: skipping corrupt outbox listen {}: \
                             corrupt observation_uuid",
                            display_label(item)
                        );
                        continue;
                    }
                };
                let row = ExportRow {
                    observation_id,
                    status: item.status.as_str(),
                    attempts: item.attempts,
                    created_at_ms: item.created_at_ms,
                    last_error: item.last_error.as_deref(),
                    record,
                };
                let line = serde_json::to_string(&row).map_err(|error| {
                    Error::Outbox(format!("cannot encode listen {observation_id}: {error}"))
                })?;
                writeln!(out, "{line}").map_err(Error::Output)?;
            }
            if skipped > 0 {
                let noun = if skipped == 1 { "listen" } else { "listens" };
                return Err(Error::Outbox(format!(
                    "skipped {skipped} corrupt {noun} during export"
                )));
            }
            Ok(())
        }
        OutboxCommand::Discard(discard) => {
            let selection = selection_of(discard)?;
            let (_held, store) = open_existing(discard.data_dir.as_deref(), env)?;
            let ids = discard_outbox_listens(&store, selection)?;
            write_mutation("discard", ids, discard.json, out)
        }
        OutboxCommand::Retry(retry) => {
            let selection = selection_of(retry)?;
            let (_held, store) = open_existing(retry.data_dir.as_deref(), env)?;
            let ids = retry_outbox_listens(&store, selection)?;
            write_mutation("retry", ids, retry.json, out)
        }
    }
}

fn write_mutation(
    action: &'static str,
    targets: Vec<Option<Id>>,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let affected = targets.len();
    let observation_ids = targets.into_iter().flatten().map(Into::into).collect();
    if json {
        let encoded = serde_json::to_string(&MutationSummary {
            action,
            affected,
            observation_ids,
        })
        .map_err(|error| Error::Output(std::io::Error::other(error)))?;
        writeln!(out, "{encoded}").map_err(Error::Output)?;
    } else {
        let verb = match action {
            "discard" => "discarded",
            "retry" => "queued for retry",
            other => other,
        };
        let noun = if affected == 1 { "listen" } else { "listens" };
        writeln!(out, "{verb} {affected} {noun}").map_err(Error::Output)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::sync::Arc;

    use ritornel_contract::ObservationId;
    use ritornel_engine::{Error as EngineError, Id, OsEntropy, ServerStore};
    use ritornel_playback::{Destination, OutboxStatus, deliver_listens_to, outbox_listens};

    use crate::cli::run;
    use crate::testing::{Scratch, SetClock, env, stage_closed};
    use crate::{EXIT_IN_USE, EXIT_USAGE, HeldDir};

    fn cli(line: &[&str]) -> (u8, String, String) {
        let args: Vec<OsString> = line.iter().map(OsString::from).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(args, &env(&[]), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn outbox_cli_lists_exports_retries_and_discards_quarantined_listens() {
        let scratch = Scratch::new();
        let data = scratch.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db_path = data.join("server.db");
        let t0 = 1_794_776_400_000_i64;
        let clock = Arc::new(SetClock::at(t0));
        let store = ServerStore::open(&db_path, clock.clone(), Arc::new(OsEntropy)).unwrap();
        let transient_id = Id::from_bytes([0x11; 16]);
        let rejected_id = Id::from_bytes([0x22; 16]);
        stage_closed(&db_path, transient_id, t0);
        stage_closed(&db_path, rejected_id, t0);

        clock.set(t0 + 200_000);
        let done = deliver_listens_to(
            &store,
            &Destination {
                library: Id::from_bytes([0x77; 16]),
                ingest: &|record| {
                    if Id::from(record.observation_id) == rejected_id {
                        Err(EngineError::RejectedListen(
                            "unknown listener on restored hub".to_owned(),
                        ))
                    } else {
                        Err(EngineError::Playback("hub offline".to_owned()))
                    }
                },
            },
            &*clock,
            &|| Ok(()),
            300_000,
            &|| false,
        )
        .unwrap();
        assert_eq!(done.failed.len(), 1);
        assert_eq!(done.quarantined.len(), 1);
        drop(store);

        let dir = data.to_str().unwrap();
        let (transient, rejected) = (
            ObservationId::from(transient_id).to_string(),
            ObservationId::from(rejected_id).to_string(),
        );

        // List all vs --quarantined.
        let (code, out, err) = cli(&["outbox", "list", "--data-dir", dir, "--json"]);
        assert_eq!((code, err.as_str()), (0, ""));
        let rows: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["status"], "retrying");
        assert_eq!(rows[1]["status"], "quarantined");
        // A listen is named as its stored record names it, with prefixed IDs.
        let mut keys: Vec<&str> = rows[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "attempts",
                "createdAtMs",
                "endReason",
                "endedAtMs",
                "lastError",
                "nextAttemptAtMs",
                "observationId",
                "playedMs",
                "rowId",
                "startedAtMs",
                "status",
                "trackId",
            ]
        );
        assert_eq!(rows[0]["observationId"], transient);
        assert!(rows[0]["trackId"].as_str().unwrap().starts_with("track_"));
        let (code, out, err) = cli(&["outbox", "list", "--data-dir", dir]);
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.starts_with(&format!("{transient}  retrying")), "{out}");

        let (code, out, err) = cli(&[
            "outbox",
            "list",
            "--quarantined",
            "--data-dir",
            dir,
            "--json",
        ]);
        assert_eq!((code, err.as_str()), (0, ""));
        let q_rows: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(q_rows.len(), 1);
        assert_eq!(q_rows[0]["observationId"], rejected);

        // Export quarantined rows as JSONL.
        let (code, out, err) = cli(&["outbox", "export", "--quarantined", "--data-dir", dir]);
        assert_eq!((code, err.as_str()), (0, ""));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1);
        let exported: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(exported["observationId"], rejected);
        assert_eq!(exported["record"]["observationId"], rejected);
        assert_eq!(exported["record"]["playedMs"], 120_000);

        // Retry quarantined row resets it to pending.
        let (code, out, err) = cli(&[
            "outbox",
            "retry",
            "--quarantined",
            "--data-dir",
            dir,
            "--json",
        ]);
        assert_eq!((code, err.as_str()), (0, ""));
        let retried: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(retried["affected"], 1);
        assert_eq!(retried["observationIds"], serde_json::json!([rejected]));
        let store = ServerStore::open(&db_path, clock.clone(), Arc::new(OsEntropy)).unwrap();
        let after_retry = outbox_listens(&store, false).unwrap();
        assert_eq!(after_retry[1].status, OutboxStatus::Pending);
        drop(store);

        // Discard by explicit ID, as the listing writes it, removes only that row.
        let (code, out, err) = cli(&["outbox", "discard", &rejected, "--data-dir", dir, "--json"]);
        assert_eq!((code, err.as_str()), (0, ""));
        let discarded: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(discarded["affected"], 1);

        let (code, out, _) = cli(&["outbox", "list", "--data-dir", dir, "--json"]);
        assert_eq!(code, 0);
        let left: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["observationId"], transient);

        // A bare UUID names the same listen.
        let bare = transient_id.to_string();
        let (code, out, err) = cli(&["outbox", "retry", &bare, "--data-dir", dir, "--json"]);
        assert_eq!((code, err.as_str()), (0, ""));
        let retried: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(retried["observationIds"], serde_json::json!([transient]));

        // Bad selection combinations exit with usage code.
        let (code, _, _) = cli(&["outbox", "discard", "--data-dir", dir]);
        assert_eq!(code, EXIT_USAGE);
        let (code, _, _) = cli(&[
            "outbox",
            "discard",
            "--all",
            "--quarantined",
            "--data-dir",
            dir,
        ]);
        assert_eq!(code, EXIT_USAGE);
        let (code, _, _) = cli(&["outbox", "discard", "not-a-uuid", "--data-dir", dir]);
        assert_eq!(code, EXIT_USAGE);
        let track = format!("track_{}", &transient["observation_".len()..]);
        let (code, _, _) = cli(&["outbox", "discard", &track, "--data-dir", dir]);
        assert_eq!(code, EXIT_USAGE);

        // Holding the directory lock (as a running server does) exits with EXIT_IN_USE.
        let _held = HeldDir::take(data.clone()).unwrap();
        let (code, _, _) = cli(&["outbox", "list", "--data-dir", dir]);
        assert_eq!(code, EXIT_IN_USE);
    }

    #[test]
    fn outbox_cli_refuses_missing_dir_and_unmigrated_db_without_modifying_disk() {
        let scratch = Scratch::new();
        let missing = scratch.path().join("does-not-exist");
        let (code, _, err) = cli(&["outbox", "list", "--data-dir", missing.to_str().unwrap()]);
        assert_ne!(code, 0);
        assert!(!err.is_empty());
        assert!(
            !missing.exists(),
            "outbox CLI must never create a missing data directory"
        );

        // Existing directory with no server.db fails cleanly without creating server.db.
        let empty = scratch.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let (code, _, err) = cli(&["outbox", "list", "--data-dir", empty.to_str().unwrap()]);
        assert_ne!(code, 0);
        assert!(!err.is_empty());
        assert!(!empty.join("server.db").exists());

        // A server.db at an older schema version is refused without running migrations.
        let old_dir = scratch.path().join("old");
        std::fs::create_dir_all(&old_dir).unwrap();
        let old_db = old_dir.join("server.db");
        {
            let conn = rusqlite::Connection::open(&old_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migration (
                    version INTEGER PRIMARY KEY, name TEXT NOT NULL, checksum BLOB NOT NULL,
                    applied_at_ms INTEGER NOT NULL
                 ) STRICT;",
            )
            .unwrap();
        }
        let (code, _, err) = cli(&["outbox", "list", "--data-dir", old_dir.to_str().unwrap()]);
        assert_ne!(code, 0);
        assert!(
            err.contains("initialized") || err.contains("migration"),
            "unexpected error: {err}"
        );
        // Verify no migration was applied.
        let conn = rusqlite::Connection::open(&old_db).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM schema_migration", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn outbox_cli_surfaces_corrupt_record_in_list_and_exports_valid_rows_around_it() {
        let scratch = Scratch::new();
        let data = scratch.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db_path = data.join("server.db");
        let t0 = 1_794_776_400_000_i64;
        let clock = Arc::new(SetClock::at(t0));
        let store = ServerStore::open(&db_path, clock, Arc::new(OsEntropy)).unwrap();
        drop(store);

        let orphan = Id::from_bytes([0x33; 16]);
        let valid = Id::from_bytes([0x44; 16]);
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        conn.execute(
            "INSERT INTO observation_outbox (
                observation_uuid, listener_uuid, played_on_server_uuid, player_uuid, track_uuid,
                audio_asset_uuid,
                copy_kind, source_item_uuid, source_revision_number, started_at_ms,
                started_mono_ms, boot_uuid, start_reason, start_position_ms, track_duration_ms,
                context_kind, shuffle, checkpoint_at_ms, checkpoint_position_ms,
                end_position_ms, end_reason, ended_at_ms, next_attempt_at_ms, queued_at_ms
             ) VALUES (
                ?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                'master', zeroblob(16), 1, ?2, 0, zeroblob(16), 'user_pick', 0, 1000,
                'manual', 0, ?2, 0, 0, 'corrupt_reason', ?2, ?2, ?2
             )",
            rusqlite::params![orphan.as_bytes().as_slice(), t0],
        )
        .unwrap();
        drop(conn);
        stage_closed(&db_path, valid, t0);

        let dir = data.to_str().unwrap();
        let (code, out, err) = cli(&["outbox", "list", "--data-dir", dir, "--json"]);
        assert_eq!((code, err.as_str()), (0, ""));
        let rows: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0]["recordError"].as_str().is_some());
        // What a record that does not read would say is left out, not null.
        for key in [
            "trackId",
            "startedAtMs",
            "endedAtMs",
            "playedMs",
            "endReason",
        ] {
            assert!(rows[0].get(key).is_none(), "{key}: {}", rows[0]);
        }
        let valid = ObservationId::from(valid).to_string();
        assert_eq!(rows[1]["observationId"], valid);
        assert!(rows[1].get("recordError").is_none(), "{}", rows[1]);

        let (code, out, err) = cli(&["outbox", "export", "--data-dir", dir]);
        assert_ne!(code, 0);
        // Valid rows after the corrupt row are still exported to stdout.
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1);
        let exported: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(exported["observationId"], valid);
        assert!(exported.get("lastError").is_none(), "{exported}");
        assert_eq!(exported["record"]["playedMs"], 120_000);
        // Corrupt row is reported clearly on stderr without misleading stdout-I/O phrasing.
        assert!(
            err.contains(&ObservationId::from(orphan).to_string()),
            "err={err}"
        );
        assert!(
            err.contains("outbox: skipped 1 corrupt listen"),
            "err={err}"
        );
        assert!(!err.contains("standard output"), "err={err}");
    }

    #[test]
    fn outbox_cli_recovers_from_malformed_listen_uuid_row() {
        let scratch = Scratch::new();
        let data = scratch.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db_path = data.join("server.db");
        let t0 = 1_794_776_400_000_i64;
        let clock = Arc::new(SetClock::at(t0));
        let store = ServerStore::open(&db_path, clock, Arc::new(OsEntropy)).unwrap();
        drop(store);

        let valid = Id::from_bytes([0x55; 16]);
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        conn.execute(
            "INSERT INTO observation_outbox (
                observation_uuid, listener_uuid, played_on_server_uuid, player_uuid, track_uuid,
                audio_asset_uuid,
                copy_kind, source_item_uuid, source_revision_number, started_at_ms,
                started_mono_ms, boot_uuid, start_reason, start_position_ms, track_duration_ms,
                context_kind, shuffle, checkpoint_at_ms, checkpoint_position_ms,
                end_position_ms, end_reason, ended_at_ms, next_attempt_at_ms, queued_at_ms,
                quarantined_at_ms
             ) VALUES (
                ?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                'master', zeroblob(16), 1, ?2, 0, zeroblob(16), 'user_pick', 0, 1000,
                'manual', 0, ?2, 0, 0, 'finished', ?2, ?2, ?2, ?2
             )",
            rusqlite::params![&[0x11_u8; 15][..], t0],
        )
        .unwrap();
        drop(conn);
        stage_closed(&db_path, valid, t0);

        let dir = data.to_str().unwrap();

        // `outbox list` surfaces both the malformed-UUID quarantined row and the valid row.
        let (code, out, err) = cli(&["outbox", "list", "--data-dir", dir, "--json"]);
        assert_eq!((code, err.as_str()), (0, ""));
        let rows: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].get("observationId").is_none(), "{}", rows[0]);
        assert_eq!(rows[0]["status"], "quarantined");
        assert!(rows[0]["recordError"].as_str().is_some());
        let valid = ObservationId::from(valid).to_string();
        assert_eq!(rows[1]["observationId"], valid);

        // `outbox export` emits the valid listen around the malformed row.
        let (code, out, err) = cli(&["outbox", "export", "--data-dir", dir]);
        assert_ne!(code, 0);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1);
        let exported: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(exported["observationId"], valid);
        assert!(err.contains("row#"), "err={err}");

        // `outbox discard --quarantined` removes the malformed row by integer row ID.
        let (code, out, err) = cli(&[
            "outbox",
            "discard",
            "--quarantined",
            "--data-dir",
            dir,
            "--json",
        ]);
        assert_eq!((code, err.as_str()), (0, ""));
        let discarded: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(discarded["affected"], 1);

        let (code, out, err) = cli(&["outbox", "list", "--data-dir", dir, "--json"]);
        assert_eq!((code, err.as_str()), (0, ""));
        let left: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["observationId"], valid);
    }
}

//! `ritornel-server outbox`: local escape hatch to inspect, export, retry, or
//! discard listens waiting in `server.db`'s delivery outbox (including rows
//! quarantined after a restored or rejecting hub refused them).
//!
//! Takes the data directory's lock, as `serve` does, so it never races a
//! running server on `server.db`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, Subcommand};
use ritornel_engine::playback::{OutboxListen, OutboxSelection};
use ritornel_engine::{Clock, Entropy, Id, OsEntropy, ServerStore, SystemClock};
use serde::Serialize;

use crate::data_dir::{self, HeldDir};
use crate::error::io_error;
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
    #[arg(value_name = "LISTEN_ID")]
    ids: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListedRow<'a> {
    listen_id: Id,
    status: &'static str,
    attempts: i64,
    created_at_ms: i64,
    next_attempt_at_ms: Option<i64>,
    last_error: Option<&'a str>,
    appearance_id: Option<Id>,
    started_at_utc_ms: Option<i64>,
    ended_at_utc_ms: Option<i64>,
    ms_played: Option<i64>,
    end_reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_error: Option<&'a str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportRow<'a> {
    listen_id: Id,
    status: &'static str,
    attempts: i64,
    created_at_ms: i64,
    last_error: Option<&'a str>,
    record: &'a ritornel_engine::ListenRecord,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MutationSummary {
    action: &'static str,
    affected: usize,
    listen_ids: Vec<Id>,
}

fn selection_of(args: &MutateArgs) -> Result<OutboxSelection, Error> {
    let modes =
        usize::from(args.quarantined) + usize::from(args.all) + usize::from(!args.ids.is_empty());
    if modes == 0 {
        return Err(Error::Usage(
            "choose listen IDs, --quarantined, or --all; try `ritornel-server --help`",
        ));
    }
    if modes > 1 {
        return Err(Error::Usage(
            "choose only one of listen IDs, --quarantined, or --all",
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
        let id = raw
            .parse::<Id>()
            .map_err(|_| Error::Usage("each listen ID must be a valid UUID"))?;
        ids.push(id);
    }
    Ok(OutboxSelection::Ids(ids))
}

fn open_existing(
    data_dir: Option<&std::path::Path>,
    env: Env<'_>,
) -> Result<(HeldDir, ServerStore), Error> {
    let resolved = data_dir::resolve(data_dir, env)?;
    let held = HeldDir::take_existing(resolved)?;
    let db = held.dir().server_db();
    if !db.is_file() {
        return Err(io_error("open", &db)(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no server.db in data directory",
        )));
    }
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let entropy: Arc<dyn Entropy> = Arc::new(OsEntropy);
    let store = ServerStore::open_existing(&db, clock, entropy)?;
    Ok((held, store))
}

fn listed_row(item: &OutboxListen) -> ListedRow<'_> {
    let record = item.record.as_ref().ok();
    ListedRow {
        listen_id: item.listen_id,
        status: item.status.as_str(),
        attempts: item.attempts,
        created_at_ms: item.created_at_ms,
        next_attempt_at_ms: item.next_attempt_at_ms,
        last_error: item.last_error.as_deref(),
        appearance_id: record.map(|r| r.appearance),
        started_at_utc_ms: record.map(|r| r.started_at_ms),
        ended_at_utc_ms: record.map(|r| r.ended_at_ms),
        ms_played: record.map(|r| r.ms_played),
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
            let items = store.outbox_listens(list.quarantined)?;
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
                    let id = item.listen_id;
                    let status = item.status.as_str();
                    write!(out, "{id}  {status}  attempts={}", item.attempts)
                        .map_err(Error::Output)?;
                    match &item.record {
                        Ok(record) => write!(out, "  played_ms={}", record.ms_played),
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
            let items = store.outbox_listens(export.quarantined)?;
            let mut skipped = 0usize;
            for item in &items {
                let record = match item.record.as_ref() {
                    Ok(record) => record,
                    Err(why) => {
                        skipped += 1;
                        let _ = writeln!(
                            err,
                            "ritornel-server: skipping corrupt outbox listen {}: {why}",
                            item.listen_id
                        );
                        continue;
                    }
                };
                let row = ExportRow {
                    listen_id: item.listen_id,
                    status: item.status.as_str(),
                    attempts: item.attempts,
                    created_at_ms: item.created_at_ms,
                    last_error: item.last_error.as_deref(),
                    record,
                };
                let line = serde_json::to_string(&row).map_err(|error| {
                    Error::Outbox(format!("cannot encode listen {}: {error}", item.listen_id))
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
            let ids = store.discard_outbox_listens(selection)?;
            write_mutation("discard", ids, discard.json, out)
        }
        OutboxCommand::Retry(retry) => {
            let selection = selection_of(retry)?;
            let (_held, store) = open_existing(retry.data_dir.as_deref(), env)?;
            let ids = store.retry_outbox_listens(selection)?;
            write_mutation("retry", ids, retry.json, out)
        }
    }
}

fn write_mutation(
    action: &'static str,
    listen_ids: Vec<Id>,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let affected = listen_ids.len();
    if json {
        let encoded = serde_json::to_string(&MutationSummary {
            action,
            affected,
            listen_ids,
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
    use std::path::Path;
    use std::sync::Arc;

    use ritornel_engine::playback::{Destination, OutboxStatus, deliver_listens_to};
    use ritornel_engine::{Clock, Error as EngineError, Id, OsEntropy, SendStamps, ServerStore};

    use crate::cli::run;
    use crate::testing::{Scratch, SetClock, env};
    use crate::{EXIT_IN_USE, EXIT_USAGE, HeldDir};

    fn stage_closed(db_path: &Path, listen_id: Id, now_ms: i64) {
        let server_id = Id::from_bytes([1; 16]);
        let listener = Id::from_bytes([2; 16]);
        let appearance = Id::from_bytes([3; 16]);
        let asset = Id::from_bytes([4; 16]);
        let source_item = Id::from_bytes([5; 16]);
        let boot = Id::from_bytes([6; 16]);
        // Stage and close a listen directly via SQL using the real schema so
        // this unit test exercises `ritornel-server outbox` end to end.
        let db = rusqlite::Connection::open(db_path).unwrap();
        db.execute(
            "INSERT INTO listen_staging (
                listen_id, listener_pid, played_on_server_pid, player_pid, appearance_pid, asset_pid,
                copy_kind, source_item_pid, source_revision_no, started_at_utc_ms, zone_name,
                started_mono_ms, boot_id, start_reason, start_position_ms, track_duration_ms,
                ms_played, heard_ranges_json, heard_ranges_approximate, max_position_ms,
                seek_count, pause_count, context_kind, shuffle,
                checkpoint_at_ms, checkpoint_position_ms, checkpoint_mono_ms,
                end_position_ms, end_reason, ended_at_utc_ms, ended_mono_ms
             ) VALUES (
                ?1, ?2, ?3, ?3, ?4, ?5, 'master', ?6, 1, ?7, 'UTC', 1000, ?8, 'user_pick', 0, 180000,
                120000, '[[0,120000]]', 0, 120000, 0, 0, 'manual', 0,
                ?9, 120000, 121000, 120000, 'finished', ?9, 121000
             )",
            rusqlite::params![
                listen_id.as_bytes().as_slice(),
                listener.as_bytes().as_slice(),
                server_id.as_bytes().as_slice(),
                appearance.as_bytes().as_slice(),
                asset.as_bytes().as_slice(),
                source_item.as_bytes().as_slice(),
                now_ms,
                boot.as_bytes().as_slice(),
                now_ms + 120_000,
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO outbox (kind, dedupe_key, next_attempt_at_ms, created_at_ms)
             VALUES ('history.ingest', ?1, ?2, ?2)",
            rusqlite::params![listen_id.as_bytes().as_slice(), now_ms + 120_000],
        )
        .unwrap();
    }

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
        let stamps = || SendStamps {
            sent_at_ms: clock.now_ms(),
            sent_mono_ms: 1_000,
            sent_boot: Id::from_bytes([6; 16]),
        };
        let done = deliver_listens_to(
            &store,
            &Destination {
                library: Id::from_bytes([0x77; 16]),
                ingest: &|record, _| {
                    if record.listen_id == rejected_id {
                        Err(EngineError::RejectedListen(
                            "unknown listener on restored hub".to_owned(),
                        ))
                    } else {
                        Err(EngineError::Playback("hub offline".to_owned()))
                    }
                },
            },
            &*clock,
            &stamps,
            &|| Ok(()),
            300_000,
            &|| false,
        )
        .unwrap();
        assert_eq!(done.failed.len(), 1);
        assert_eq!(done.quarantined.len(), 1);
        drop(store);

        let dir = data.to_str().unwrap();

        // List all vs --quarantined.
        let (code, out, err) = cli(&["outbox", "list", "--data-dir", dir, "--json"]);
        assert_eq!((code, err.as_str()), (0, ""));
        let rows: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["status"], "retrying");
        assert_eq!(rows[1]["status"], "quarantined");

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
        assert_eq!(q_rows[0]["listenId"], rejected_id.to_string());

        // Export quarantined rows as JSONL.
        let (code, out, err) = cli(&["outbox", "export", "--quarantined", "--data-dir", dir]);
        assert_eq!((code, err.as_str()), (0, ""));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1);
        let exported: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(exported["listenId"], rejected_id.to_string());
        assert_eq!(exported["record"]["msPlayed"], 120_000);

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
        assert_eq!(retried["listenIds"][0], rejected_id.to_string());
        let store = ServerStore::open(&db_path, clock.clone(), Arc::new(OsEntropy)).unwrap();
        let after_retry = store.outbox_listens(false).unwrap();
        assert_eq!(after_retry[1].status, OutboxStatus::Pending);
        drop(store);

        // Discard by explicit ID removes only that row.
        let rejected_str = rejected_id.to_string();
        let (code, out, err) = cli(&[
            "outbox",
            "discard",
            &rejected_str,
            "--data-dir",
            dir,
            "--json",
        ]);
        assert_eq!((code, err.as_str()), (0, ""));
        let discarded: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(discarded["affected"], 1);

        let (code, out, _) = cli(&["outbox", "list", "--data-dir", dir, "--json"]);
        assert_eq!(code, 0);
        let left: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["listenId"], transient_id.to_string());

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
        conn.execute(
            "INSERT INTO outbox (kind, dedupe_key, next_attempt_at_ms, created_at_ms)
             VALUES ('history.ingest', ?1, ?2, ?2)",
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
        assert_eq!(rows[1]["listenId"], valid.to_string());

        let (code, out, err) = cli(&["outbox", "export", "--data-dir", dir]);
        assert_ne!(code, 0);
        // Valid rows after the corrupt row are still exported to stdout.
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1);
        let exported: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(exported["listenId"], valid.to_string());
        assert_eq!(exported["record"]["msPlayed"], 120_000);
        // Corrupt row is reported clearly on stderr without misleading stdout-I/O phrasing.
        assert!(err.contains(&orphan.to_string()), "err={err}");
        assert!(
            err.contains("outbox: skipped 1 corrupt listen"),
            "err={err}"
        );
        assert!(!err.contains("standard output"), "err={err}");
    }
}

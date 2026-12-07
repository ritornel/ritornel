//! A rebuild's command, its guard, its retries and what it mends, on
//! invented scrobbles.

use ritornel_store::{InvalidationSet, WriteScope};
use std::sync::Arc;

use ritornel_domain::history::PlayRule;
use ritornel_source::{Batch, Identifiers, ImportRecord, Span, TrackText};
use ritornel_store::{Command, Fingerprint};

use super::{BATCH, Phase};
use crate::history_store::derive_every_play_by;
use crate::testing::{CountingEntropy, FixedClock};
use crate::{Error, History, Id, LibraryStore, Observations, ServerStore, WriteRequest};

/// 2026-11-15 21:00:00 UTC.
const T0: i64 = 1_794_776_400_000;
const HOUR: i64 = 3_600_000;
/// How many plays the rig holds.
const PLAYS: i64 = 3;

fn request(method: &'static str) -> WriteRequest {
    WriteRequest {
        method,
        command: None,
        client: None,
    }
}

/// A library holding [`PLAYS`] scrobbles, each of its own song.
fn rig() -> LibraryStore {
    let clock = Arc::new(FixedClock::at(T0));
    let entropy = Arc::new(CountingEntropy::default());
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = LibraryStore::create_in_memory(
        &server,
        request("library.create"),
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    scrobble(&library, 0..PLAYS);
    library
}

/// Scrobbles each of `songs`, an hour apart, each of its own song.
fn scrobble(library: &LibraryStore, songs: std::ops::Range<i64>) {
    let history = History::new(library);
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let records = songs
        .map(|at| {
            let (played_at_ms, title) = (T0 - (at + 1) * HOUR, format!("Song {at}"));
            let mut source_key = played_at_ms.to_be_bytes().to_vec();
            source_key.extend_from_slice(title.as_bytes());
            ImportRecord {
                source_key,
                played_at_ms,
                track: TrackText {
                    artist: "Calla Brandt".to_owned(),
                    album: Some("Low Tide".to_owned()),
                    title,
                },
                ids: Identifiers::default(),
                payload_json: "{}".to_owned(),
            }
        })
        .collect();
    let batch = Batch {
        records,
        span: Span {
            from_ms: T0 - 100 * HOUR,
            to_ms: T0,
        },
        cursor: format!("{{\"readBefore\":{}}}", T0 / 1000),
    };
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
}

/// Another rule than the one in force, which every play is judged by.
fn other() -> PlayRule {
    PlayRule {
        version: PlayRule::CURRENT.version + 1,
        ..PlayRule::CURRENT
    }
}

fn one(library: &LibraryStore, sql: &'static str) -> String {
    library
        .read(move |connection| {
            Ok(connection.query_row(sql, [], |row| row.get::<_, rusqlite::types::Value>(0))?)
        })
        .map(|value| format!("{value:?}"))
        .unwrap()
}

fn pending(library: &LibraryStore) -> String {
    one(library, "SELECT history_rebuild_pending FROM library_meta")
}

/// Rebuilds by `rule` for `command`, running `between` after each
/// attempt's batches, and says how many plays there were, are and changed.
fn rebuild(
    library: &LibraryStore,
    rule: PlayRule,
    command: Option<Command>,
    between: impl Fn(&History<'_>, usize) -> Result<(), Error>,
) -> Result<String, Error> {
    let request = WriteRequest {
        command,
        ..request("history.rebuild")
    };
    History::new(library).project_history(
        request,
        rule,
        |rebuilt| format!("{} {} {}", rebuilt.before, rebuilt.after, rebuilt.changed),
        |history, attempt, phase| match phase {
            Phase::AfterSnapshot => Ok(()),
            Phase::AfterBatches => between(history, attempt),
        },
    )
}

fn command(params: &[u8]) -> Command {
    Command {
        id: Id::from_bytes([7; 16]),
        fingerprint: Fingerprint::of("history.rebuild", params),
    }
}

/// Judges every play by `rule` again, as a write that changes what plays
/// derive from does.
fn judge_by(history: &History<'_>, rule: PlayRule) -> Result<(), Error> {
    let scoped = request("test.judge").scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    history.write(scoped, move |write| {
        derive_every_play_by(write, rule)?;
        Ok(String::new())
    })?;
    Ok(())
}

#[test]
fn repeated_command_answers_from_receipt_without_marking() {
    let library = rig();
    let first = rebuild(&library, other(), Some(command(b"a")), |_, _| Ok(())).unwrap();
    assert_eq!(first, "3 3 3");
    let revision = library.meta().unwrap().revision;
    // The rebuild a second call would run never begins: were it to, it
    // would change nothing, and say so.
    let again = rebuild(&library, other(), Some(command(b"a")), |_, _| {
        panic!("a replay rebuilt")
    });
    assert_eq!(again.unwrap(), first);
    assert_eq!(library.meta().unwrap().revision, revision);
    assert_eq!(pending(&library), "Integer(0)");
}

#[test]
fn key_used_with_other_params_is_refused_without_marking() {
    let library = rig();
    rebuild(&library, other(), Some(command(b"a")), |_, _| Ok(())).unwrap();
    let revision = library.meta().unwrap().revision;
    let mismatched = rebuild(&library, other(), Some(command(b"b")), |_, _| Ok(()));
    assert!(
        matches!(mismatched, Err(Error::CommandMismatch { .. })),
        "{mismatched:?}"
    );
    assert_eq!(library.meta().unwrap().revision, revision);
    assert_eq!(pending(&library), "Integer(0)");
}

#[test]
fn second_rebuild_in_process_is_refused_while_one_runs() {
    let library = rig();
    let running = library.rebuilding_history().unwrap();
    let refused = rebuild(&library, other(), None, |_, _| Ok(()));
    assert!(
        matches!(refused, Err(Error::HistoryRebuilding)),
        "{refused:?}"
    );
    assert_eq!(pending(&library), "Integer(0)");
    drop(running);
    assert_eq!(
        rebuild(&library, other(), None, |_, _| Ok(())).unwrap(),
        "3 3 3"
    );
}

#[test]
fn stale_attempt_begins_again_and_counts_each_play_once() {
    let library = rig();
    // The first attempt's plays are judged by the rule in force again
    // before it finishes, so the second changes every one once more.
    let changed = rebuild(&library, other(), None, |history, attempt| {
        if attempt == 1 {
            judge_by(history, PlayRule::CURRENT)?;
        }
        Ok(())
    });
    assert_eq!(changed.unwrap(), "3 3 3");
    assert_eq!(pending(&library), "Integer(0)");
    assert_eq!(
        one(&library, "SELECT min(play_rule_version) FROM play_event"),
        format!("Integer({})", other().version)
    );
}

#[test]
fn last_attempt_derives_in_its_write_and_counts_each_play_once() {
    let library = rig();
    // Every attempt goes stale, so the last derives every play in its write,
    // changing again the plays its batches changed.
    let changed = rebuild(&library, other(), None, |history, _| {
        judge_by(history, PlayRule::CURRENT)
    });
    assert_eq!(changed.unwrap(), "3 3 3");
    assert_eq!(pending(&library), "Integer(0)");
    assert_eq!(
        one(&library, "SELECT min(play_rule_version) FROM play_event"),
        format!("Integer({})", other().version)
    );
}

#[test]
fn rebuild_mends_links_gone_astray() {
    let library = rig();
    let links = "SELECT (SELECT count(*) FROM play_event_artist)
                        || '/'
                        || (SELECT count(*) FROM play_event WHERE heard_album_id IS NOT NULL)";
    assert_eq!(one(&library, links), "Text(\"3/3\")");
    let scoped = request("test.unlink").scoped(WriteScope::NonCatalog, InvalidationSet::STATS);
    library
        .write(scoped, |write| {
            write.connection().execute_batch(
                "DELETE FROM play_event_artist WHERE id = (SELECT min(id) FROM play_event_artist);
                 UPDATE play_event SET heard_album_id = NULL, album_spelling = NULL
                 WHERE id = (SELECT max(id) FROM play_event WHERE heard_album_id IS NOT NULL);",
            )?;
            Ok(String::new())
        })
        .unwrap();
    assert_eq!(one(&library, links), "Text(\"2/2\")");
    let rebuilt = rebuild(&library, PlayRule::CURRENT, None, |_, _| Ok(())).unwrap();
    assert_eq!(one(&library, links), "Text(\"3/3\")");
    assert_eq!(rebuilt, "3 3 2");
    // Whole again, a rebuild changes nothing.
    let again = rebuild(&library, PlayRule::CURRENT, None, |_, _| Ok(())).unwrap();
    assert_eq!(again, "3 3 0");
}

#[test]
fn batches_hold_at_most_a_batch_of_plays_stored_or_derived() {
    // Plays stored that derive to none at all are dropped a batch at a
    // time, never in one write.
    let stored: Vec<Vec<u8>> = (0..2 * BATCH + 1)
        .map(|at| (at as u32).to_be_bytes().to_vec())
        .collect();
    let bounds = super::bounds(stored.iter().collect());
    assert_eq!(
        bounds,
        vec![
            Some(stored[BATCH - 1].clone()),
            Some(stored[2 * BATCH - 1].clone()),
            None
        ]
    );
    assert_eq!(super::bounds(std::collections::BTreeSet::new()), vec![None]);
}

#[test]
fn batch_leaves_plays_stored_since_its_snapshot() {
    let library = rig();
    let snapshot = library
        .read_snapshot(|connection| super::snapshot(connection, other()))
        .unwrap();
    // Two plays arrive after the snapshot, before its batch.
    scrobble(&library, PLAYS..PLAYS + 2);
    let scoped = request("test.batch").scoped(WriteScope::NonCatalog, InvalidationSet::STATS);
    let written = History::new(&library)
        .write(scoped, move |write| {
            let changes = super::commit_batch(
                write.connection(),
                write.rev(),
                None,
                None,
                (&snapshot.stored, snapshot.last_observation),
                &snapshot.plays,
            )?;
            Ok(changes.len().to_string())
        })
        .unwrap();
    assert_eq!(written.result_json, "3");
    assert_eq!(
        one(
            &library,
            "SELECT group_concat(play_rule_version) FROM (
               SELECT play_rule_version FROM play_event ORDER BY play_rule_version)"
        ),
        format!(
            "Text(\"{0},{0},{1},{1},{1}\")",
            PlayRule::CURRENT.version,
            other().version
        )
    );
}

#[test]
fn rebuild_mends_names_heard_and_drops_those_unheard() {
    let library = rig();
    let names = "SELECT group_concat(name, '/') FROM (SELECT name FROM heard_artist ORDER BY id)";
    assert_eq!(one(&library, names), "Text(\"Calla Brandt\")");
    let scoped = request("test.astray").scoped(WriteScope::NonCatalog, InvalidationSet::STATS);
    library
        .write(scoped, |write| {
            write.connection().execute_batch(
                "UPDATE heard_artist SET name = 'Someone Else';
                 UPDATE heard_album SET name = 'Elsewhere';
                 INSERT INTO heard_artist (name_key, name, rev) VALUES ('nobody', 'Nobody', 1);",
            )?;
            Ok(String::new())
        })
        .unwrap();
    assert_eq!(
        rebuild(&library, PlayRule::CURRENT, None, |_, _| Ok(())).unwrap(),
        "3 3 0"
    );
    assert_eq!(one(&library, names), "Text(\"Calla Brandt\")");
    assert_eq!(
        one(&library, "SELECT group_concat(name) FROM heard_album"),
        "Text(\"Low Tide\")"
    );
}

#[test]
fn key_taken_during_rebuild_still_clears_its_mark() {
    for (params, answer) in [(&b"b"[..], None), (b"a", Some("taken"))] {
        let library = rig();
        // Another call takes the rebuild's key before its last write.
        let rebuilt = rebuild(
            &library,
            other(),
            Some(command(b"a")),
            |history, attempt| {
                if attempt == 1 {
                    let request = WriteRequest {
                        command: Some(command(params)),
                        ..request("history.rebuild")
                    };
                    history.write(
                        request.scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
                        |_| Ok("taken".to_owned()),
                    )?;
                }
                Ok(())
            },
        );
        match answer {
            Some(answer) => assert_eq!(rebuilt.unwrap(), answer),
            None => assert!(
                matches!(rebuilt, Err(Error::CommandMismatch { .. })),
                "{rebuilt:?}"
            ),
        }
        assert_eq!(pending(&library), "Integer(0)");
        assert_eq!(
            one(&library, "SELECT min(play_rule_version) FROM play_event"),
            format!("Integer({})", other().version)
        );
    }
}

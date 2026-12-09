//! A restored copy of an on-demand backup, compared table by table with the
//! idle hub it was taken from, as "Verifying backups and restores" in
//! docs/internals/cutover.md describes.
//!
//! The hub is built through its calls: two Last.fm accounts signed in
//! against the fake service, scrobbling on, and plays sent and accepted.
//! What only an import or an earlier restore leaves behind (a dormant hold,
//! a post-restore window, a delivery an import marked to be sent again) is
//! written into the stopped hub's library before the backup is taken.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    LibraryCreate, LibraryScan, PlaybackPlay, ServerBackup, ServerStatus, SourcesAdd, TracksList,
};
use ritornel_client::contract::{
    BackupParams, CONTRACT_VERSION, ClientKind, CommandId, Event, HelloParams, LibraryCreateParams,
    ListParams, NoParams, PlaySource, PlaybackPlayParams, ScanStartParams, SourcesAddParams,
    TokenRole, Topic,
};
use ritornel_engine::{Clock, OsEntropy, SystemClock};
use ritornel_lastfm::fake::{API_KEY, API_SECRET, FakeLastfm};
use ritornel_server::{
    Bounds, HeldDir, LastfmRun, Listen, Output, PlaybackRun, Run, Server, WatchRun,
};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

use super::support::{Scratch, bounded, key};
use super::tone;

/// The detail an import leaves on a delivery the service does not have.
const SEND_AGAIN: &str = "an import found that the service does not have it";

// The source runs two hours before the restore, including its last folder scan.
#[derive(Debug)]
struct SourceClock;

impl Clock for SourceClock {
    fn now_ms(&self) -> i64 {
        SystemClock.now_ms() - 2 * 60 * 60 * 1000
    }
}

async fn start(data_dir: &Path, run: Run) -> (Server, Client) {
    let server = Server::start_run(
        HeldDir::take(data_dir.to_path_buf()).unwrap(),
        Listen::on_port(0),
        Arc::new(SourceClock),
        Arc::new(OsEntropy),
        Bounds::default(),
        Run {
            name: Some("Rehearsal Hub".to_owned()),
            watch: WatchRun::on(),
            ..run
        },
    )
    .await
    .unwrap();
    let (outgoing, incoming) = server.connect_in_memory(TokenRole::Owner);
    let client = Client::over_memory(outgoing, incoming);
    hello(&client).await;
    (server, client)
}

async fn hello(client: &Client) {
    client
        .hello(&HelloParams {
            presence: None,
            name: "restore-diff-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
}

/// A run that plays at a hundred times real time and talks to `fake`.
fn with_lastfm(fake: &FakeLastfm, backup_dir: &Path) -> Run {
    Run {
        playback: PlaybackRun {
            output: Some(Output::Null { speed: 100 }),
            ..PlaybackRun::default()
        },
        lastfm: LastfmRun {
            credentials: Some(ritornel_lastfm::ApiCredentials::new(API_KEY, API_SECRET)),
            base_url: Some(fake.base_url()),
            ..LastfmRun::default()
        },
        backup_dir: Some(backup_dir.to_path_buf()),
        ..Run::default()
    }
}

async fn sign_in(client: &Client, fake: &FakeLastfm) {
    fake.approve_after(0);
    let login = client
        .call_raw("lastfm.signInStart", json!({}))
        .await
        .unwrap();
    let finish = json!({
        "serviceAuthId": login["serviceAuthId"],
        "commandId": CommandId::from(key()),
    });
    client
        .call_raw("lastfm.signInFinish", finish)
        .await
        .unwrap();
}

async fn scan(client: &mut Client, folder: &Path) {
    let source = client
        .call::<SourcesAdd>(&SourcesAddParams {
            command_id: key().into(),
            name: "music".to_owned(),
            path: folder.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap()
        .source;
    client.subscribe(&[Topic::Jobs]).await.unwrap();
    let job = client
        .call::<LibraryScan>(&ScanStartParams {
            command_id: key().into(),
            source_id: source.source_id,
        })
        .await
        .unwrap()
        .job;
    loop {
        if let Event::Jobs(event) = client.next_event().await.unwrap().unwrap()
            && event.job.job_id == job.job_id
            && event.job.state.ended()
        {
            break;
        }
    }
    client.unsubscribe(&[Topic::Jobs]).await.unwrap();
}

fn read_only(path: &Path) -> Connection {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// Waits until `sql`, read from the running server's `db`, counts `want`.
async fn until_counts(db: &Path, sql: &str, want: i64) {
    while count(&read_only(db), sql) != want {
        // sleep: the scrobbler's answer lands in the library with no event a
        // test can follow; `bounded` limits the wait.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A backup taken on demand, retried while the library is still settling.
async fn backup(client: &Client) -> PathBuf {
    loop {
        match client
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
        {
            Ok(done) => return PathBuf::from(done.backup.path.unwrap()),
            Err(ritornel_client::Error::Call(rpc))
                if rpc.data.details.get("reason").and_then(|r| r.as_str())
                    == Some("library_settling") =>
            {
                // sleep: between retries while catalog projection settles;
                // `bounded` limits the wait.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(other) => panic!("the backup failed: {other:?}"),
        }
    }
}

/// The tables `schema/tables.toml` lists for `db`, and whether each is
/// backed up. The manifest lists base tables, so the library's FTS table,
/// rebuilt with the catalog, is added as `ritornel-diff` adds it.
fn tables(db: &str) -> Vec<(String, bool)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/tables.toml");
    let manifest: toml::Table = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    manifest[db]
        .as_table()
        .unwrap()
        .iter()
        .map(|(name, table)| (name.clone(), table["backup"].as_bool().unwrap()))
        .chain((db == "library").then(|| ("search_text".to_owned(), false)))
        .collect()
}

type Rows = BTreeMap<String, BTreeMap<String, Value>>;

/// A table's columns as `SELECT *` reads them, generated ones included,
/// and its rows by key: a setting's `key`, the FTS table's `rowid`, or else
/// its primary key.
fn rows(db: &Connection, table: &str) -> (Vec<String>, Rows) {
    let key: Vec<String> = if table.ends_with("_setting") {
        vec!["key".to_owned()]
    } else if table == "search_text" {
        vec!["rowid".to_owned()]
    } else {
        let mut info = db.prepare(&format!("PRAGMA table_xinfo({table})")).unwrap();
        let mut key: Vec<(i64, String)> = info
            .query_map([], |row| Ok((row.get(5)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        key.retain(|(at, _)| *at > 0);
        key.sort();
        key.into_iter().map(|(_, name)| name).collect()
    };
    assert!(!key.is_empty(), "{table} has no key");
    let rowid = if table == "search_text" {
        "rowid, "
    } else {
        ""
    };
    let mut select = db
        .prepare(&format!("SELECT {rowid}* FROM {table}"))
        .unwrap();
    let names: Vec<String> = select.column_names().map(str::to_owned).collect();
    for column in &key {
        assert!(names.contains(column), "{table} reads no {column}");
    }
    let mut found = Rows::new();
    let mut cursor = select.query([]).unwrap();
    while let Some(row) = cursor.next().unwrap() {
        let values: BTreeMap<String, Value> = names
            .iter()
            .enumerate()
            .map(|(at, name)| (name.clone(), row.get(at).unwrap()))
            .collect();
        let at = key
            .iter()
            .map(|column| match &values[column] {
                Value::Integer(n) => n.to_string(),
                Value::Text(text) => text.clone(),
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>()
            .join("|");
        assert!(
            found.insert(at, values).is_none(),
            "duplicate key in {table}"
        );
    }
    (names, found)
}

/// How a table's rows in the restored copy differ from the source's.
#[derive(Debug, Default, PartialEq)]
struct Diff {
    added: BTreeSet<String>,
    removed: BTreeSet<String>,
    changed: BTreeMap<String, BTreeSet<String>>,
}

fn diff(source: &Rows, restored: &Rows) -> Diff {
    let mut diff = Diff::default();
    for (key, before) in source {
        let Some(after) = restored.get(key) else {
            diff.removed.insert(key.clone());
            continue;
        };
        let columns: BTreeSet<String> = before
            .iter()
            .filter(|(column, value)| after[*column] != **value)
            .map(|(column, _)| column.clone())
            .collect();
        if !columns.is_empty() {
            diff.changed.insert(key.clone(), columns);
        }
    }
    for key in restored.keys().filter(|key| !source.contains_key(*key)) {
        diff.added.insert(key.clone());
    }
    diff
}

fn set<const N: usize>(items: [&str; N]) -> BTreeSet<String> {
    items.into_iter().map(str::to_owned).collect()
}

fn check_search_index(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("INSERT INTO search_text(search_text) VALUES('integrity-check')")
}

#[test]
fn stale_search_index_fails_verification_with_identical_rows() {
    let source = Connection::open_in_memory().unwrap();
    let restored = Connection::open_in_memory().unwrap();
    for db in [&source, &restored] {
        db.execute_batch(
            "CREATE VIRTUAL TABLE search_text USING fts5(
                 title, artist, album, tokenize = 'trigram remove_diacritics 1'
             );
             INSERT INTO search_text(title) VALUES ('Kites');",
        )
        .unwrap();
    }
    // Change the indexed terms, then put only the stored text back.
    restored
        .execute_batch(
            "UPDATE search_text SET title = 'Stones';
             UPDATE search_text_content SET c0 = 'Kites';",
        )
        .unwrap();
    assert_eq!(rows(&source, "search_text"), rows(&restored, "search_text"));
    check_search_index(&source).unwrap();
    assert_eq!(
        check_search_index(&restored)
            .unwrap_err()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_on_demand_backup_differs_only_in_the_seven_documented_tables() {
    bounded(async {
        let scratch = Scratch::new("ritornel-restore-diff-");
        let source_dir = scratch.0.join("source");
        let backups = scratch.0.join("backups");
        std::fs::create_dir(&backups).unwrap();
        let folder = scratch.0.join("music");
        std::fs::create_dir(&folder).unwrap();
        // Long enough for a play to count and be sent.
        tone::write_aiff(&folder.join("01.aiff"), "Paper Kites", "1", 440.0, 40);
        tone::write_aiff(&folder.join("02.aiff"), "River Stones", "2", 660.0, 40);

        // An account signed in once and signed out: the hub keeps it.
        let former = FakeLastfm::start("former", vec![]);
        let (server, mut client) = start(&source_dir, with_lastfm(&former, &backups)).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan(&mut client, &folder).await;
        sign_in(&client, &former).await;
        let out = json!({ "commandId": CommandId::from(key()) });
        client.call_raw("lastfm.signOut", out).await.unwrap();
        drop(client);
        server.stop().await.unwrap();

        // The account in use, scrobbling, with both plays accepted.
        let fake = FakeLastfm::start("someone", vec![]);
        let (server, client) = start(&source_dir, with_lastfm(&fake, &backups)).await;
        sign_in(&client, &fake).await;
        let on = json!({ "on": true, "commandId": CommandId::from(key()) });
        client.call_raw("lastfm.setScrobbling", on).await.unwrap();
        let tracks = client
            .call::<TracksList>(&ListParams::default())
            .await
            .unwrap()
            .items;
        assert_eq!(tracks.len(), 2);
        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: tracks.iter().map(|track| track.track_id).collect(),
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        let library_db = source_dir.join("library.db");
        let accepted = "SELECT count(*) FROM history_delivery WHERE state = 'accepted'";
        until_counts(&library_db, accepted, 2).await;
        until_counts(
            &source_dir.join("server.db"),
            "SELECT count(*) FROM job \
            WHERE state IN ('queued', 'running', 'canceling')",
            0,
        )
        .await;
        // An earlier backup, so the verified one is a repeated backup.
        let earlier = backup(&client).await;
        drop(client);
        server.stop().await.unwrap();

        // A backup that failed after it, which the next one clears.
        Connection::open(source_dir.join("server.db"))
            .unwrap()
            .execute(
                "INSERT INTO server_setting (key, value_json) VALUES ('backup.failed',
                 '{\"at_ms\":5000,\"message\":\"the disk was full\"}')",
                [],
            )
            .unwrap();

        // What an import and an earlier restore would have left.
        let library = Connection::open(&library_db).unwrap();
        let account = |name: &str| -> String {
            let uuid: [u8; 16] = library
                .query_row(
                    "SELECT public_uuid FROM service_account WHERE account_name = ?1",
                    [name],
                    |row| row.get(0),
                )
                .unwrap();
            ritornel_client::contract::Id::from_bytes(uuid).to_string()
        };
        let (someone, former_id) = (account("someone"), account("former"));
        let rev = count(&library, "SELECT rev FROM library_meta");
        let marked = count(&library, "SELECT min(id) FROM history_delivery");
        library
            .execute(
                "INSERT INTO library_setting (key, value_json, rev) VALUES
                 (?1, '{\"takenAtMs\":1000,\"sinceMs\":2000}', ?3),
                 (?2, json_object('takenAtMs', 3000, 'reconciledAtMs',
                    CAST(unixepoch('subsec') * 1000 AS INTEGER)), ?3)",
                (
                    format!("scrobbling.held_until_import.{former_id}"),
                    format!("scrobbling.restored.{someone}"),
                    rev,
                ),
            )
            .unwrap();
        library
            .execute(
                "UPDATE history_delivery SET state = 'unknown', detail = ?2,
                 accepted_artist = NULL, accepted_title = NULL,
                 next_attempt_at_ms = updated_at_ms WHERE id = ?1",
                (marked, SEND_AGAIN),
            )
            .unwrap();
        drop(library);

        // The idle hub, with no Last.fm credentials, backed up and stopped.
        let idle = Run {
            backup_dir: Some(backups.clone()),
            ..Run::default()
        };
        let (server, client) = start(&source_dir, idle).await;
        let taken = backup(&client).await;
        drop(client);
        server.stop().await.unwrap();

        let scratch_backups = scratch.0.join("scratch-backups");
        std::fs::create_dir(&scratch_backups).unwrap();
        let restore = |dir: &Path, no_watch: bool| {
            std::fs::create_dir(dir).unwrap();
            for name in ["server.db", "library.db"] {
                std::fs::copy(taken.join(name), dir.join(name)).unwrap();
            }
            assert!(!dir.join("credential").exists());
            let mut args = vec![
                "--backup-dir",
                scratch_backups.to_str().unwrap(),
                "--no-volumes",
                "--no-media-session",
                "--output",
                "none",
            ];
            if no_watch {
                args.push("--no-watch");
            }
            super::process::Server::start(dir, &args)
        };

        // Control: normal startup queues a durable scan absent from the source.
        let control_dir = scratch.0.join("watching");
        let control = restore(&control_dir, false);
        let startup_scans = "SELECT count(*) FROM job WHERE kind = 'scan'
                             AND json_extract(params_json, '$.trigger') = 'start'";
        let before = count(&read_only(&source_dir.join("server.db")), startup_scans);
        until_counts(&control_dir.join("server.db"), startup_scans, before + 1).await;
        control.stop(&control_dir);

        let restored_dir = scratch.0.join("restored");
        let server = restore(&restored_dir, true);
        until_counts(
            &restored_dir.join("library.db"),
            "SELECT count(*) FROM library_meta \
            WHERE catalog_revision != projected_catalog_revision OR history_rebuild_pending",
            0,
        )
        .await;
        // The restored server answers with the credential it wrote.
        let client = ritornel_client::local::find(&restored_dir)
            .await
            .unwrap()
            .connect()
            .await
            .unwrap();
        hello(&client).await;
        let status = client.call::<ServerStatus>(&NoParams {}).await.unwrap();
        let watch = status.watch.unwrap();
        assert!(watch.enabled);
        assert_eq!(
            watch.off.as_deref(),
            Some("this run of the server does not watch")
        );
        drop(client);
        server.stop(&restored_dir);

        // The FTS5 check takes a writable connection to each stopped library's copy.
        for (name, dir) in [("source", &source_dir), ("restored", &restored_dir)] {
            assert!(!dir.join("library.db-wal").exists());
            let copy = scratch.0.join(format!("{name}-verify.db"));
            std::fs::copy(dir.join("library.db"), &copy).unwrap();
            check_search_index(&Connection::open(copy).unwrap()).unwrap_or_else(|error| {
                panic!("{name} search_text failed integrity-check: {error}")
            });
        }

        let mut found = BTreeMap::new();
        for db in ["server", "library"] {
            let file = format!("{db}.db");
            let (before, after) = (
                read_only(&source_dir.join(&file)),
                read_only(&restored_dir.join(&file)),
            );
            for (table, backed_up) in tables(db) {
                if !backed_up && db == "server" {
                    continue;
                }
                let ((columns, from), (restored_columns, to)) =
                    (rows(&before, &table), rows(&after, &table));
                assert_eq!(columns, restored_columns, "{db}.{table} columns differ");
                let played = [
                    "play_event",
                    "heard_artist",
                    "heard_album",
                    "album_play_totals",
                    "listener_recording_state",
                    "search_text",
                ];
                if played.contains(&table.as_str()) {
                    assert!(!from.is_empty(), "the source has no {table}");
                }
                if table == "listener_recording_state" {
                    // A generated column, read and compared, and the last.
                    assert!(columns.contains(&"loved".to_owned()));
                    assert_eq!(columns.last().map(String::as_str), Some("rev"));
                }
                let changes = diff(&from, &to);
                if changes != Diff::default() {
                    assert!(backed_up, "derived {db}.{table} differs: {changes:?}");
                    found.insert(format!("{db}.{table}"), (changes, from, to));
                }
            }
        }
        assert_eq!(
            found.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "library.history_delivery",
                "library.library_meta",
                "library.library_revision",
                "library.library_setting",
                "server.server_setting",
                "server.service_session",
                "server.session",
            ],
            "{found:#?}"
        );

        // 1. Scrobbling unbound: `scrobble_from_ms` and nothing else.
        let (changes, from, to) = &found["server.service_session"];
        assert!(changes.added.is_empty() && changes.removed.is_empty());
        for (row, columns) in &changes.changed {
            assert_eq!(columns, &set(["scrobble_from_ms"]));
            assert!(matches!(from[row]["scrobble_from_ms"], Value::Integer(_)));
            assert_eq!(to[row]["scrobble_from_ms"], Value::Null);
        }
        assert_eq!(changes.changed.len(), 1);

        // 2. The place scrobbling was bound to, and the backup's own record:
        // the copy keeps the earlier backup and the failure this one cleared.
        let (changes, from, to) = &found["server.server_setting"];
        assert_eq!(
            changes,
            &Diff {
                added: set(["backup.failed"]),
                removed: set(["lastfm.scrobbling_place"]),
                changed: BTreeMap::from([("backup.last".to_owned(), set(["value_json"]))]),
            }
        );
        let path = |rows: &Rows| {
            let Value::Text(json) = &rows["backup.last"]["value_json"] else {
                panic!("{rows:?}");
            };
            let last: serde_json::Value = serde_json::from_str(json).unwrap();
            PathBuf::from(last["path"].as_str().unwrap())
        };
        assert_eq!((path(from), path(to)), (taken.clone(), earlier));
        assert_eq!(
            to["backup.failed"]["value_json"],
            Value::Text(r#"{"at_ms":5000,"message":"the disk was full"}"#.to_owned())
        );

        // 3. The local owner's session revoked, and one new one issued.
        let (changes, from, to) = &found["server.session"];
        assert!(changes.removed.is_empty());
        assert_eq!(changes.changed.len(), 1);
        for (row, columns) in &changes.changed {
            assert_eq!(columns, &set(["revoked_at_ms"]));
            assert_eq!(from[row]["is_local_owner"], Value::Integer(1));
            assert_eq!(from[row]["revoked_at_ms"], Value::Null);
        }
        assert_eq!(changes.added.len(), 1);
        for row in &changes.added {
            assert_eq!(to[row]["is_local_owner"], Value::Integer(1));
            assert_eq!(to[row]["revoked_at_ms"], Value::Null);
        }

        // 4. A hold for each account, and no post-restore window.
        let (changes, _, to) = &found["library.library_setting"];
        let held = |id: &str| format!("scrobbling.held_until_import.{id}");
        assert_eq!(changes.added, set([held(&someone).as_str()]));
        assert_eq!(
            changes.removed,
            set([format!("scrobbling.restored.{someone}").as_str()])
        );
        assert_eq!(
            changes.changed,
            BTreeMap::from([(held(&former_id), set(["rev", "value_json"]))])
        );
        let Value::Text(dormant) = &to[&held(&former_id)]["value_json"] else {
            panic!("{to:?}");
        };
        let dormant: serde_json::Value = serde_json::from_str(dormant).unwrap();
        assert_eq!(dormant["takenAtMs"], 1000);
        assert!(
            dormant["sinceMs"]
                .as_i64()
                .is_some_and(|since| since > 2000)
        );
        let Value::Text(created) = &to[&held(&someone)]["value_json"] else {
            panic!("{to:?}");
        };
        let created: serde_json::Value = serde_json::from_str(created).unwrap();
        assert!(created["sinceMs"].as_i64().is_some());

        // 5. The delivery marked to be sent again is unmarked; the
        // accepted one is untouched.
        let (changes, from, to) = &found["library.history_delivery"];
        assert!(changes.added.is_empty() && changes.removed.is_empty());
        assert_eq!(
            changes.changed,
            BTreeMap::from([(
                marked.to_string(),
                set(["detail", "next_attempt_at_ms", "rev", "updated_at_ms"])
            )])
        );
        assert_eq!(from.len(), 2);
        assert_eq!(to[&marked.to_string()]["next_attempt_at_ms"], Value::Null);

        // 6 and 7. One write: the hold stamped at the first start.
        let (changes, from, to) = &found["library.library_meta"];
        assert_eq!(
            changes.changed,
            BTreeMap::from([("1".to_owned(), set(["rev"]))])
        );
        let (Value::Integer(before), Value::Integer(after)) = (&from["1"]["rev"], &to["1"]["rev"])
        else {
            panic!("{from:?} {to:?}");
        };
        assert_eq!(*after, before + 1);
        let (_, _, settings) = &found["library.library_setting"];
        for id in [&someone, &former_id] {
            assert_eq!(settings[&held(id)]["rev"], Value::Integer(*after));
        }
        let (changes, _, to) = &found["library.library_revision"];
        assert_eq!(changes.added, set([after.to_string().as_str()]));
        assert!(changes.removed.is_empty() && changes.changed.is_empty());
        assert_eq!(
            to[&after.to_string()]["method"],
            Value::Text("history.deliver".to_owned())
        );
    })
    .await;
}

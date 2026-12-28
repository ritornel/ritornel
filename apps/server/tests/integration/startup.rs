//! What a start does about data another build left, or a start cut off, and
//! what a scan puts right that a start would have missed.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use ritornel_client::contract::methods::{JobsGet, LibraryScan, SourcesAdd};
use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, HelloParams, JobGetParams, ScanStartParams, SourceId,
    SourcesAddParams, TokenRole,
};
use ritornel_client::{Client, contract};
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_server::{HeldDir, Listen, Server};
use rusqlite::Connection;

use super::support::{Scratch, WAIT, album, bounded, invent, key};

/// An invented library, with its catalog and plays as another build left
/// them. It has more plays than one batch of a rebuild, which is 500.
fn left_by_another_build(scratch: &Scratch) -> Connection {
    let data = scratch.data_dir();
    let extra = [
        "--albums", "3", "--plays", "510", "--years", "1", "--zone", "UTC",
    ];
    invent(&data, &scratch.root(), &extra);
    let library = Connection::open(data.join("library.db")).unwrap();
    library
        .execute_batch(
            "INSERT INTO library_setting (key, value_json, rev)
               VALUES ('identity.versions', '{\"extractor\":1}', 1);
             UPDATE play_event SET grouper_version = 1;
             UPDATE source_item_facts SET extractor_version = 1;",
        )
        .unwrap();
    library
}

/// How many files' facts are from another extractor, how many files' gain is
/// unread, and how many plays are of another rule.
fn stale(library: &Connection) -> (i64, i64, i64) {
    let sql = "SELECT (SELECT count(*) FROM source_item_facts WHERE extractor_version = 1),
                      (SELECT count(*) FROM source_item_facts WHERE NOT gain_read),
                      (SELECT count(*) FROM play_event WHERE grouper_version = 1)";
    library
        .query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
}

async fn try_start(data: &Path) -> Result<Server, ritornel_server::Error> {
    let held = HeldDir::take(data.to_owned()).unwrap();
    let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
    Server::start(held, Listen::on_port(0), clock, entropy).await
}

async fn start(data: &Path) -> (Server, Client) {
    let server = try_start(data).await.unwrap();
    let (outgoing, incoming) = server.connect_in_memory(TokenRole::Owner);
    let client = Client::over_memory(outgoing, incoming);
    let hello = HelloParams {
        presence: None,
        name: "startup-test".to_owned(),
        kind: ClientKind::Cli,
        version: "1".to_owned(),
        contract_version: CONTRACT_VERSION,
        min_contract_version: contract::MIN_CONTRACT_VERSION,
    };
    client.hello(&hello).await.unwrap();
    (server, client)
}

async fn scan(client: &Client, source_id: SourceId) {
    let params = ScanStartParams {
        command_id: key().into(),
        source_id,
    };
    let mut job = client.call::<LibraryScan>(&params).await.unwrap().job;
    while !job.state.ended() {
        // sleep: asks again until the job has ended, within the test's bound.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let params = JobGetParams { job_id: job.job_id };
        job = client.call::<JobsGet>(&params).await.unwrap().job;
    }
    assert_eq!(job.state, contract::JobState::Succeeded, "{job:?}");
}

const STALE_FACTS: &str = "UPDATE source_item_facts SET extractor_version = 1
    WHERE revision_id = (SELECT min(revision_id) FROM source_item_facts)";
const UNREAD_GAIN: &str = "UPDATE source_item_facts SET gain_read = 0
    WHERE revision_id = (SELECT max(revision_id) FROM source_item_facts)";
/// The second play: a start looks at the first and the last.
const STALE_PLAY: &str = "UPDATE play_event SET grouper_version = 1
    WHERE id = (SELECT id FROM play_event ORDER BY id LIMIT 1 OFFSET 1)";

/// Marks that are wrong all the same, so that a start believes them, are
/// found out after it: each scan looks at every file and play, though no file
/// changed, also where something else changed the library while the server ran.
#[tokio::test(flavor = "multi_thread")]
async fn scan_derives_what_start_missed() {
    bounded(async {
        let scratch = Scratch::new("ritornel-server-startup-");
        let (data, music) = (scratch.data_dir(), album(&scratch));
        let library = left_by_another_build(&scratch);
        let (server, client) = start(&data).await;
        let add = SourcesAddParams {
            command_id: key().into(),
            name: "music".to_owned(),
            path: music.to_str().unwrap().to_owned(),
        };
        let source = client.call::<SourcesAdd>(&add).await.unwrap().source;
        scan(&client, source.source_id).await;
        assert_eq!(stale(&library), (0, 0, 0));
        // Each alone, so that none is put right along with another.
        for change in [STALE_FACTS, UNREAD_GAIN, STALE_PLAY] {
            assert_eq!(library.execute(change, []).unwrap(), 1);
            scan(&client, source.source_id).await;
            assert_eq!(stale(&library), (0, 0, 0), "{change}");
        }
        server.stop().await.unwrap();

        assert_eq!(library.execute(STALE_PLAY, []).unwrap(), 1);
        let (server, client) = start(&data).await;
        assert_eq!(stale(&library), (0, 0, 1), "the start believed the marks");
        scan(&client, source.source_id).await;
        assert_eq!(stale(&library), (0, 0, 0));
        server.stop().await.unwrap();
    })
    .await;
}

/// The reconciler's first look after a start checks every file, with no scan.
#[tokio::test(flavor = "multi_thread")]
async fn first_look_after_start_derives_stale_files() {
    bounded(async {
        let scratch = Scratch::new("ritornel-server-startup-");
        let library = left_by_another_build(&scratch);
        let data = scratch.data_dir();
        try_start(&data).await.unwrap().stop().await.unwrap();
        for change in [STALE_FACTS, UNREAD_GAIN] {
            assert_eq!(library.execute(change, []).unwrap(), 1);
            let server = try_start(&data).await.unwrap();
            while stale(&library) != (0, 0, 0) {
                // sleep: looks again until it is put right, within the test's bound.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            server.stop().await.unwrap();
        }
    })
    .await;
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let (path, to) = {
            let entry = entry.unwrap();
            (entry.path(), to.join(entry.file_name()))
        };
        if path.is_dir() {
            copy_dir(&path, &to);
        } else {
            std::fs::copy(&path, &to).unwrap();
        }
    }
}

/// What the library derives, without the revisions it was derived at.
fn derived(data: &Path) -> Vec<String> {
    let library = Connection::open(data.join("library.db")).unwrap();
    [
        "SELECT value_json FROM library_setting WHERE key = 'identity.versions'",
        "SELECT (projected_catalog_revision >= catalog_revision) || ':' || history_rebuild_pending
         FROM library_meta",
        "SELECT group_concat(line) FROM (SELECT revision_id || ':' || extractor_version || ':'
           || gain_read || ':' || claims_json AS line FROM source_item_facts ORDER BY revision_id)",
        "SELECT group_concat(line) FROM (SELECT hex(public_uuid) || ':' || id || ':'
           || ifnull(display_title, '') || ':' || plays AS line FROM track ORDER BY id)",
        "SELECT group_concat(line) FROM (SELECT hex(public_uuid) || ':' || ifnull(track_id, '')
           || ':' || counts || ':' || play_rule_version || ':' || grouper_version AS line
           FROM play_event ORDER BY public_uuid)",
    ]
    .iter()
    .map(|sql| library.query_row(sql, [], |row| row.get(0)).unwrap())
    .collect()
}

fn revision(library: &Connection) -> i64 {
    let sql = "SELECT rev FROM library_meta";
    library.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// Copies what another build left to a data directory of its own, and opens
/// its library.
fn copy_of(scratch: &Scratch, name: &str) -> (PathBuf, Connection) {
    let data = scratch.0.join(name);
    copy_dir(&scratch.data_dir(), &data);
    let library = Connection::open(data.join("library.db")).unwrap();
    library.busy_timeout(WAIT).unwrap();
    (data, library)
}

/// What a start that nothing cuts off derives, and the revisions of its
/// library before and after.
async fn left_alone(scratch: &Scratch) -> (Vec<String>, i64, i64) {
    drop(left_by_another_build(scratch));
    let (data, library) = copy_of(scratch, "alone");
    let from = revision(&library);
    try_start(&data).await.unwrap().stop().await.unwrap();
    assert_eq!(stale(&library), (0, 0, 0));
    let plays: i64 = library
        .query_row("SELECT count(*) FROM play_event", [], |row| row.get(0))
        .unwrap();
    assert!(plays > 500, "{plays} plays are one batch");
    (derived(&data), from, revision(&library))
}

/// A start after an upgrade that ends at any of its writes leaves marks that
/// do not agree, or nothing stale: the next one ends where one left alone
/// does. The library refuses each write after a chosen one here, so that
/// what is committed is just what a crash there leaves.
#[tokio::test(flavor = "multi_thread")]
async fn start_after_one_cut_off_at_any_write_ends_as_one_left_alone() {
    bounded(async {
        let scratch = Scratch::new("ritornel-server-startup-");
        let (expected, from, to) = left_alone(&scratch).await;
        for last in from..to {
            let (data, library) = copy_of(&scratch, &format!("cut-off-{last}"));
            library
                .execute_batch(&format!(
                    "CREATE TRIGGER cut_off BEFORE INSERT ON library_revision
                       WHEN NEW.rev > {last}
                       BEGIN SELECT RAISE(ABORT, 'cut off here'); END;"
                ))
                .unwrap();
            if let Ok(server) = try_start(&data).await {
                assert_eq!(derived(&data), expected, "it listened after {last}");
                server.stop().await.unwrap();
            }
            assert_eq!(revision(&library), last);
            library.execute_batch("DROP TRIGGER cut_off").unwrap();
            try_start(&data).await.unwrap().stop().await.unwrap();
            assert_eq!(derived(&data), expected, "cut off after {last}");
        }
    })
    .await;
}

/// A server's process, killed when the test is done with it.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

/// The same after a real kill, which leaves the write-ahead log behind.
/// Where in the start it lands is not known: the test above has each place.
#[tokio::test(flavor = "multi_thread")]
async fn start_after_a_kill_ends_as_one_left_alone() {
    bounded(async {
        let scratch = Scratch::new("ritornel-server-startup-");
        let (expected, from, _) = left_alone(&scratch).await;
        let (data, library) = copy_of(&scratch, "killed");
        let server = Command::new(env!("CARGO_BIN_EXE_ritornel-server"))
            .envs([("RITORNEL_NO_VOLUMES", "1"), ("RITORNEL_NO_LOOKUPS", "1")])
            .args(["serve", "--listen", "127.0.0.1:0", "--output", "null"])
            .args(["--no-watch", "--data-dir"])
            .arg(&data)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn();
        let mut server = Process(server.unwrap());
        while revision(&library) == from {
            let ended = server.0.try_wait().unwrap();
            assert_eq!(ended, None, "the server ended before it wrote anything");
            // sleep: looks again until the first write, within the test's bound.
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        drop(server);
        try_start(&data).await.unwrap().stop().await.unwrap();
        assert_eq!(derived(&data), expected);
    })
    .await;
}

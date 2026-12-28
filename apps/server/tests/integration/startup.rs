//! What a start does about data another build left, or a start cut off, and
//! what a scan puts right that a start would have missed.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
/// them.
fn left_by_another_build(scratch: &Scratch) -> Connection {
    let data = scratch.data_dir();
    let extra = [
        "--albums", "3", "--plays", "60", "--years", "1", "--zone", "UTC",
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

async fn start(data: &Path) -> (Server, Client) {
    let held = HeldDir::take(data.to_owned()).unwrap();
    let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
    let server = Server::start(held, Listen::on_port(0), clock, entropy);
    let server = server.await.unwrap();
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

/// Marks that are wrong all the same, so that a start believes them, are
/// found out by the next scan, though no file changed.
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
        server.stop().await.unwrap();
        assert_eq!(stale(&library), (0, 0, 0));

        library
            .execute_batch(
                "UPDATE source_item_facts SET extractor_version = 1
                   WHERE revision_id = (SELECT min(revision_id) FROM source_item_facts);
                 UPDATE source_item_facts SET gain_read = 0
                   WHERE revision_id = (SELECT max(revision_id) FROM source_item_facts);
                 UPDATE play_event SET grouper_version = 1
                   WHERE id = (SELECT min(id) + 1 FROM play_event);",
            )
            .unwrap();
        let (server, client) = start(&data).await;
        assert_eq!(stale(&library), (1, 1, 1), "the start believed the marks");
        scan(&client, source.source_id).await;
        assert_eq!(stale(&library), (0, 0, 0));
        server.stop().await.unwrap();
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

/// A server killed at any of the writes its start makes after an upgrade
/// leaves marks that do not agree, or nothing stale: the next start ends
/// where one that nothing cut off does.
#[test]
fn start_after_a_kill_at_any_write_ends_as_one_left_alone() {
    let scratch = Scratch::new("ritornel-server-startup-");
    drop(left_by_another_build(&scratch));
    let run = |data: &Path| {
        Command::new(env!("CARGO_BIN_EXE_ritornel-server"))
            .envs([("RITORNEL_NO_VOLUMES", "1"), ("RITORNEL_NO_LOOKUPS", "1")])
            .args(["serve", "--listen", "127.0.0.1:0", "--output", "null"])
            .args(["--no-watch", "--data-dir"])
            .arg(data)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    // Starts a server and kills it once its library is `writes` past `from`,
    // or it is ready. It returns whether it was ready.
    let killed = |data: &Path, writes: i64| {
        let library = Connection::open(data.join("library.db")).unwrap();
        library.busy_timeout(WAIT).unwrap();
        let revision = || -> i64 {
            let sql = "SELECT rev FROM library_meta";
            library.query_row(sql, [], |row| row.get(0)).unwrap()
        };
        let (from, mut server) = (revision(), run(data));
        let deadline = Instant::now() + WAIT;
        let mut ready = false;
        while !ready && revision() < from + writes {
            ready = data.join("server.json").exists();
            assert!(Instant::now() < deadline, "the server never got ready");
            // sleep: looks again until the write is there, within the deadline.
            std::thread::sleep(Duration::from_millis(1));
        }
        server.kill().unwrap();
        server.wait().unwrap();
        ready
    };
    let alone = scratch.0.join("alone");
    copy_dir(&scratch.data_dir(), &alone);
    assert!(killed(&alone, i64::MAX / 2));
    let library = Connection::open(alone.join("library.db")).unwrap();
    assert_eq!(stale(&library), (0, 0, 0));
    drop(library);
    let expected = derived(&alone);
    for writes in 1.. {
        let cut_off = scratch.0.join(format!("cut-off-{writes}"));
        copy_dir(&scratch.data_dir(), &cut_off);
        let ready = killed(&cut_off, writes);
        std::fs::remove_file(cut_off.join("server.json")).ok();
        assert!(killed(&cut_off, i64::MAX / 2));
        assert_eq!(derived(&cut_off), expected, "killed after {writes} writes");
        if ready {
            assert!(writes > 2, "a start after an upgrade makes several writes");
            break;
        }
    }
}

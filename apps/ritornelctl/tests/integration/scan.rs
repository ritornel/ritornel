//! The real `ritornelctl` scanning a folder on the real `ritornel-server`,
//! and a scan that the server's death cuts off being taken up by the next
//! run. See "Jobs and outbox" in docs/internals/server.md.
//!
//! As in `status.rs`, `ritornel-server` is taken from beside `ritornelctl`,
//! where a build of the workspace puts it, and nothing here sleeps: each
//! wait is for a process to print a line or to end, and is bounded by
//! [`WAIT`].

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::support::{ABORTED, Scratch, Server, json, logs, ok, ritornelctl, until};

fn scratch() -> Scratch {
    Scratch::new("ritornelctl-scan-")
}

/// A folder of the audio fixtures: three files that are audio, and one
/// that is not.
fn music(scratch: &Scratch) -> PathBuf {
    let fixtures = Path::new("../../fixtures/audio");
    // The path a scan is given is made real, so the test names it so.
    let folder = scratch.0.canonicalize().unwrap().join("music");
    for (to, fixture) in [
        ("Tin Weather/02.flac", "a.flac"),
        ("Tin Weather/copy.mp3", "a.mp3"),
        ("loose.ogg", "a.retagged.ogg"),
        ("broken.flac", "not-audio.flac"),
    ] {
        let to = folder.join(to);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(fixtures.join(fixture), to).unwrap();
    }
    folder
}

#[test]
fn scan_adds_the_folder_scans_it_and_the_stats_say_what_came_out() {
    let scratch = scratch();
    let (data_dir, music) = (scratch.data_dir(), music(&scratch));
    let folder = music.to_str().unwrap();
    let server = Server::start(&data_dir, &[]);

    // With no library there is nothing to scan into.
    let (code, _, stderr) = ritornelctl(&data_dir, &["scan", folder]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("this server holds no library"), "{stderr}");
    ok(&data_dir, &["library", "create"]);
    assert_eq!(ok(&data_dir, &["jobs"]), "No jobs.\n");

    let (code, stdout, stderr) = ritornelctl(&data_dir, &["scan", folder]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "{stdout}");
    assert!(stdout.contains("succeeded: 4 of 4 files read"), "{stdout}");
    for line in [
        "State             succeeded\n",
        "Files found       4\n",
        "New               4\n",
        "Unreadable        1\n",
        "Bindings written  3\n",
        "Recordings made   2\n",
        "Releases made     1\n",
        "Could not be read:\n  broken.flac  ",
    ] {
        assert!(stdout.contains(line), "{line}: {stdout}");
    }

    let stdout = ok(&data_dir, &["library", "stats"]);
    for line in [
        "Files             4\n",
        "Unreadable        1 (25.0%)\n",
        "With an MBID      2 (50.0%)\n",
        "Artists           2\n",
        "Release groups    1\n",
        "Releases          1\n",
        "Recordings        2\n",
        "Tracks            3\n",
        "Loose tracks      1\n",
        "Need review       0 (0.0%)\n",
        "Groups with kind  1 (100.0%)\n",
        "  from a tag      1 (100.0%)\n",
        "  new             2 (66.7%)\n",
        "  tags_duration   1 (33.3%)\n",
        "  flac            1 (33.3%)\n",
        "  ep              1 (100.0%)\n",
        "       1  unsupported: ",
    ] {
        assert!(stdout.contains(line), "{line}: {stdout}");
    }

    // The folder is a source now, so a second scan adds nothing: it finds
    // every file unchanged, and the library stays at its revision. The first was
    // resolved at 4, and at 5 it was noted that there was nothing to join.
    until(&data_dir, &["library", "stats"], |stats| {
        stats["libraryRevision"] == 5
    });
    let again = json(&data_dir, &["scan", folder]);
    assert_eq!(again["job"]["state"], "succeeded");
    assert_eq!(again["job"]["scan"]["unchanged"], 4);
    assert_eq!(json(&data_dir, &["library", "stats"])["libraryRevision"], 5);
    // The server watches its sources, and the system may tell it of a
    // change in the folder after the scans, so it may have rescanned it as
    // well: every job listed is a scan, and the second scan is one.
    let listed = json(&data_dir, &["jobs"]);
    let jobs = listed["jobs"].as_array().unwrap();
    assert!(jobs.len() >= 2, "{listed}");
    assert!(jobs.iter().all(|job| job["kind"] == "scan"), "{listed}");
    assert!(
        jobs.iter().any(|job| job["jobId"] == again["job"]["jobId"]),
        "{listed}"
    );
    let one = json(
        &data_dir,
        &["jobs", again["job"]["jobId"].as_str().unwrap()],
    );
    assert_eq!(one["job"], again["job"]);

    // `--no-wait` returns the job at once, and it is the server's to
    // finish: stopping the server waits for the step in hand and no more.
    let started = json(&data_dir, &["scan", folder, "--no-wait"]);
    assert!(started["job"]["jobId"].is_string());
    // Nothing was written under the folder.
    assert_eq!(std::fs::read_dir(&music).unwrap().count(), 3);
    server.stop();
    assert!(!data_dir.join("library.db-wal").exists());
}

#[test]
fn a_scan_cut_off_when_the_server_dies_is_taken_up_by_the_next_run_and_finishes() {
    let scratch = scratch();
    let (data_dir, music) = (scratch.data_dir(), music(&scratch));
    let folder = music.to_str().unwrap();

    // A server that reads one file a step, and dies straight after the
    // library commit of the scan's second step, before that step's
    // checkpoint is saved: a kill at the worst moment.
    let dying = Server::start(
        &data_dir,
        &[
            ("RITORNEL_TEST_SCAN_BATCH_FILES", "1"),
            ("RITORNEL_TEST_FAIL_AFTER_SCAN_STEP", "2"),
        ],
    );
    ok(&data_dir, &["library", "create"]);
    let started = json(&data_dir, &["scan", folder, "--no-wait"]);
    let job_id = started["job"]["jobId"].as_str().unwrap().to_owned();
    // It was killed by a signal, not stopped: no exit code, and it left
    // `server.json` behind.
    let ended = dying.ended();
    assert_eq!(ended.code(), ABORTED, "the server ended with {ended}");
    assert!(data_dir.join("server.json").exists());
    assert_eq!(ritornelctl(&data_dir, &["status"]).0, Some(4));

    // The next run finds the job claimed by a run that is gone, queues it
    // again, and carries it on from what it had committed. Asking for a
    // scan of the same folder waits for whatever scan there is.
    let server = Server::start(&data_dir, &[]);
    let (code, _, stderr) = ritornelctl(&data_dir, &["scan", folder]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(logs(&data_dir).contains("jobs that an earlier run left are queued again"));

    let resumed = json(&data_dir, &["jobs", &job_id]);
    assert_eq!(resumed["job"]["state"], "succeeded");
    // Two files had been committed when the server died. The job found
    // them unchanged, and read only the other two.
    assert_eq!(resumed["job"]["scan"]["files"], 4);
    assert_eq!(resumed["job"]["scan"]["unchanged"], 2);
    assert_eq!(resumed["job"]["scan"]["unreadable"], 1);
    let stats = json(&data_dir, &["library", "stats"]);
    assert_eq!(stats["files"], 4);
    assert_eq!(stats["unresolved"], 0);
    assert_eq!(
        (&stats["recordings"], &stats["releases"], &stats["tracks"]),
        (&Value::from(2), &Value::from(1), &Value::from(3))
    );
    // No step was done twice. The run that died wrote two files in two
    // steps, and this one wrote the other two in one and then resolved the
    // library (4 writes after creation and source = 6, or 7 when startup
    // catch-up projects the two already-durable files before the resumed
    // scan writes the remaining pair). A look for joins that found none is
    // one more, before the scan and after it.
    let rev = stats["libraryRevision"].as_u64();
    assert!(matches!(rev, Some(6..=9)), "unexpected revision: {rev:?}");
    server.stop();
}

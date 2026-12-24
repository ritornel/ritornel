//! The desktop's launcher, `ritornel_client::launch`, with the real
//! `ritornel-server`: it starts a server only when none is running, owns
//! only the one it started, loses a race to start one gracefully, and stops
//! its own cleanly. See "Process lifecycle" in docs/internals/server.md.
//!
//! Every server here plays through the null output, makes no sound, stays
//! out of the system's media session, and listens on a port the system
//! picks.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use ritornel_client::contract::methods::{
    LibraryCreate, LibraryScan, PlaybackGet, PlaybackPlay, SourcesAdd, SourcesItems,
};
use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, Event, HelloParams, LibraryCreateParams, PlaySource,
    PlaybackGetParams, PlaybackPlayParams, PlaybackStatus, ScanStartParams, SourcesAddParams,
    SourcesItemsParams, Topic,
};
use ritornel_client::launch::{Launcher, Program, STOP_WAIT, Stopped};
use ritornel_client::local::LocalServer;
use ritornel_client::{Client, Error, NotRunning};

use super::support::{Scratch, WAIT, terminate};

fn scratch() -> Scratch {
    Scratch::canonical("ritornel-launch-")
}

/// The server as the app would start it, but quiet and on any port.
fn program() -> Program {
    let mut program = Program::new(env!("CARGO_BIN_EXE_ritornel-server"));
    program.args = ["--listen", "127.0.0.1:0", "--output", "null"]
        .map(OsString::from)
        .to_vec();
    program.env = vec![
        ("RITORNEL_NO_MEDIA_SESSION".into(), "1".into()),
        ("RITORNEL_NO_VOLUMES".into(), "1".into()),
        ("RITORNEL_NO_LOOKUPS".into(), "1".into()),
    ];
    program
}

fn launcher(data_dir: &Path) -> Arc<Launcher> {
    Arc::new(Launcher::new(data_dir.to_owned(), Some(program())))
}

async fn shutdown(launcher: Arc<Launcher>) -> Option<Stopped> {
    tokio::task::spawn_blocking(move || launcher.shutdown(STOP_WAIT))
        .await
        .unwrap()
}

/// Finds or starts the server as the app does. Told that one is starting,
/// which a launcher that lost the race to start one says when the winner's
/// server takes more than a moment to say where it listens, it looks again.
async fn find_or_start(launcher: &Launcher) -> LocalServer {
    loop {
        match launcher.find_or_start().await {
            Err(Error::NotRunning {
                why: NotRunning::Starting,
                ..
            }) => {
                // sleep: between looks; the caller's WAIT bounds them.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            found => return found.unwrap(),
        }
    }
}

async fn hello(client: &Client) {
    client
        .hello(&HelloParams {
            presence: None,
            name: "launch-test".to_owned(),
            kind: ClientKind::Desktop,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
}

fn assert_stopped_cleanly(stopped: Option<Stopped>, data_dir: &Path) {
    assert!(
        matches!(&stopped, Some(Stopped::Exited(status)) if status.success()),
        "{stopped:?}"
    );
    assert!(!data_dir.join("server.json").exists());
    // Both write-ahead logs were emptied, and SQLite removes an empty one.
    assert!(!data_dir.join("server.db-wal").exists());
    assert!(!data_dir.join("library.db-wal").exists());
}

#[tokio::test]
async fn the_first_launch_starts_and_owns_a_server_and_the_next_attaches_to_it() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let data_dir = scratch.data_dir();
        let first = launcher(&data_dir);
        let found = first.find_or_start().await.unwrap();
        let pid = first.owned_pid().unwrap();
        hello(&found.connect().await.unwrap()).await;

        // Another app on the same directory uses that server and owns none.
        let second = launcher(&data_dir);
        let attached = second.find_or_start().await.unwrap();
        assert_eq!(attached.descriptor.server_id, found.descriptor.server_id);
        assert_eq!(second.owned_pid(), None);
        assert!(shutdown(second).await.is_none());
        // Finding again starts nothing new.
        first.find_or_start().await.unwrap();
        assert_eq!(first.owned_pid(), Some(pid));

        assert_stopped_cleanly(shutdown(first.clone()).await, &data_dir);
        assert_eq!(first.owned_pid(), None);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn two_launches_at_once_end_on_one_server_and_one_owns_it() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let data_dir = scratch.data_dir();
        let (one, other) = (launcher(&data_dir), launcher(&data_dir));
        let (a, b) = tokio::join!(find_or_start(&one), find_or_start(&other));
        assert_eq!(a.descriptor.server_id, b.descriptor.server_id);
        let owners: Vec<u32> = [one.owned_pid(), other.owned_pid()]
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(owners.len(), 1, "{owners:?}");
        let stopped = shutdown(one).await.or(shutdown(other).await);
        assert_stopped_cleanly(stopped, &data_dir);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_server_started_by_hand_is_used_and_never_stopped() {
    let scratch = scratch();
    let data_dir = scratch.data_dir();
    let by_hand = Command::new(env!("CARGO_BIN_EXE_ritornel-server"))
        .env("RITORNEL_NO_VOLUMES", "1")
        .env("RITORNEL_NO_LOOKUPS", "1")
        .arg("serve")
        .arg("--data-dir")
        .arg(&data_dir)
        .args(["--listen", "127.0.0.1:0", "--output", "none"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // The server logs to a file and says on stderr only what went wrong,
        // which then shows with the failing test.
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    // Killed if the test fails before it is stopped, so that it outlives
    // nothing.
    let mut by_hand = Killed(by_hand);
    let mut ready = String::new();
    BufReader::new(by_hand.0.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert!(ready.starts_with("ready "), "{ready:?}");

    let launched = tokio::time::timeout(WAIT, async {
        let launcher = launcher(&data_dir);
        let found = launcher.find_or_start().await.unwrap();
        assert_eq!(launcher.owned_pid(), None);
        assert!(shutdown(launcher).await.is_none());
        // Still there, for the app that comes next.
        let again = ritornel_client::local::find(&data_dir).await.unwrap();
        assert_eq!(again.descriptor.server_id, found.descriptor.server_id);
    })
    .await;
    terminate(by_hand.0.id());
    let ended = by_hand.0.wait().unwrap();
    assert!(ended.success(), "the server ended with {ended}");
    launched.unwrap();
}

/// A child process that is killed when it is dropped, as when a test fails
/// before it has stopped it.
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One track of forty seconds of tone, as 16-bit WAV at 8 kHz.
pub(super) fn long_track(folder: &Path) {
    let (rate, seconds): (u32, u32) = (8000, 40);
    let frames = rate * seconds;
    let data = frames * 2;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    for part in [
        &b"RIFF"[..],
        &(36 + data).to_le_bytes(),
        b"WAVEfmt ",
        &16_u32.to_le_bytes(),
        &1_u16.to_le_bytes(),
        &1_u16.to_le_bytes(),
        &rate.to_le_bytes(),
        &(rate * 2).to_le_bytes(),
        &2_u16.to_le_bytes(),
        &16_u16.to_le_bytes(),
        b"data",
        &data.to_le_bytes(),
    ] {
        bytes.extend_from_slice(part);
    }
    for frame in 0..frames {
        let t = f64::from(frame) / f64::from(rate);
        let sample = (0.25 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::create_dir_all(folder).unwrap();
    std::fs::File::create(folder.join("01 Tone.wav"))
        .unwrap()
        .write_all(&bytes)
        .unwrap();
}

#[tokio::test]
async fn quitting_pauses_what_plays_and_the_next_start_is_where_it_stopped() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let data_dir = scratch.data_dir();
        let folder = scratch.0.join("music/Invented");
        long_track(&folder);

        let first = launcher(&data_dir);
        let mut client = first
            .find_or_start()
            .await
            .unwrap()
            .connect()
            .await
            .unwrap();
        hello(&client).await;
        let key = || ritornel_client::idempotency_key().unwrap();
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let source = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "music".to_owned(),
                path: (scratch.0.join("music").to_str().unwrap()).to_owned(),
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
        let tracks = client
            .call::<SourcesItems>(&SourcesItemsParams {
                path: folder.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .tracks;
        client.subscribe(&[Topic::Progress]).await.unwrap();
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
        loop {
            if let Event::Progress(progress) = client.next_event().await.unwrap().unwrap()
                && progress.playing
                && progress.position_ms >= 1_000
            {
                break;
            }
        }

        // The app quits.
        drop(client);
        assert_stopped_cleanly(shutdown(first).await, &data_dir);

        // The next start finds the track paused where it was.
        let next = launcher(&data_dir);
        let client = next.find_or_start().await.unwrap().connect().await.unwrap();
        hello(&client).await;
        let state = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(state.status, PlaybackStatus::Paused);
        assert!(
            (1_000..40_000).contains(&state.position_ms),
            "{}",
            state.position_ms
        );
        drop(client);
        assert_stopped_cleanly(shutdown(next).await, &data_dir);
    })
    .await
    .unwrap();
}

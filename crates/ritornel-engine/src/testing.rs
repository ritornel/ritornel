//! A fixed clock and a predictable source of bytes, for the tests.

use std::sync::atomic::{AtomicI64, AtomicU8, Ordering};

use ritornel_contract::LibraryChange;

use crate::{Clock, Entropy, Error};

/// A clock that says what it was last told.
#[derive(Debug)]
pub(crate) struct FixedClock(AtomicI64);

impl FixedClock {
    pub(crate) fn at(now_ms: i64) -> Self {
        Self(AtomicI64::new(now_ms))
    }

    pub(crate) fn set(&self, now_ms: i64) {
        self.0.store(now_ms, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Bytes that count up from 0 and wrap, so every run draws the same ones.
#[derive(Debug, Default)]
pub(crate) struct CountingEntropy(AtomicU8);

impl Entropy for CountingEntropy {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), Error> {
        for byte in bytes {
            *byte = self.0.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

/// A directory that is removed when the test ends.
#[derive(Debug)]
pub(crate) struct Scratch(std::path::PathBuf);

impl Scratch {
    pub(crate) fn new() -> Self {
        let path = tempfile::Builder::new()
            .prefix("ritornel-engine-test-")
            .tempdir()
            .unwrap()
            .keep();
        Self(path)
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A WAV file of CD audio exactly `sectors` long, its samples made from
/// `seed` so that no two seeds share audio.
pub(crate) fn cd_wav(sectors: u32, seed: u32) -> Vec<u8> {
    let frames = sectors * 588;
    let data = frames * 4;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&44_100u32.to_le_bytes());
    bytes.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for frame in 0..frames {
        let sample = (frame.wrapping_mul(seed.wrapping_mul(2_654_435_761)) >> 16) as u16;
        bytes.extend_from_slice(&sample.to_le_bytes());
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

/// Runs a scan of `source` in `store` as the server's job runner would,
/// under command `cmd_byte`, claimed by `claim_byte`.
pub(crate) fn scan_on_disk(
    server: &crate::ServerStore,
    store: &crate::LibraryStore,
    source: &crate::Source,
    cmd_byte: u8,
    claim_byte: u8,
) {
    server
        .start_job(
            crate::Command {
                id: crate::Id::from_bytes([cmd_byte; 16]),
                fingerprint: crate::Fingerprint::of("test.scan", &[cmd_byte]),
            },
            "library.scan",
            crate::NewJob {
                kind: "scan",
                dedupe_key: source.name.clone(),
                target_kind: "source",
                target: source.public_id,
                params_json: "{}".to_owned(),
                session: None,
            },
        )
        .unwrap();
    let job = server
        .claim_job(crate::Id::from_bytes([claim_byte; 16]))
        .unwrap()
        .unwrap();
    let job_id = job.id;
    crate::run_scan(job, server, store, crate::ScanSettings::default()).unwrap();
    server
        .finish_job(job_id, crate::JobState::Succeeded, None)
        .unwrap();
}

/// The closed `library.db` in `dir` of the hub `HUB`, its one source
/// holding two invented files, scanned: source items and revisions 1 and 2.
pub(crate) fn scanned_library(dir: &std::path::Path) -> std::path::PathBuf {
    let clock = std::sync::Arc::new(FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(CountingEntropy::default());
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let music = dir.join("music");
    std::fs::create_dir_all(&music).unwrap();
    server.add_root("main", music.to_str().unwrap()).unwrap();
    for (file, fixture) in [("01.flac", "a.flac"), ("02.flac", "b.flac")] {
        std::fs::copy(
            crate::media_fixtures::fixtures().join(fixture),
            music.join(file),
        )
        .unwrap();
    }
    let path = dir.join("library.db");
    let request = |method| crate::WriteRequest {
        method,
        command: None,
        client: None,
    };
    let hub = crate::ServerIdentity {
        server_id: HUB,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &path,
        &hub,
        request("library.create"),
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    store
        .add_source(request("sources.add"), "main", |s, _| {
            s.public_id.to_string()
        })
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x10, 0x11);
    store.close().unwrap();
    path
}

/// The hub of [`scanned_library`].
pub(crate) const HUB: crate::Id = crate::Id::from_bytes([0x51; 16]);

/// What each write committed tells library subscribers, by the name the
/// write gives, in the order they committed: what [`told`] heard.
pub(crate) struct Told(std::sync::mpsc::Receiver<(&'static str, Vec<LibraryChange>)>);

impl Told {
    /// What was told since it was last asked.
    pub(crate) fn since(&self) -> Vec<(&'static str, Vec<LibraryChange>)> {
        self.0.try_iter().collect()
    }
}

/// Listens to every write `library` commits from now on.
pub(crate) fn told(library: &crate::LibraryStore) -> Told {
    let (send, commits) = std::sync::mpsc::channel();
    library.on_commit(std::sync::Arc::new(move |commit: crate::Committed| {
        let _ = send.send((commit.method, commit.touched.library_changes()));
    }));
    Told(commits)
}

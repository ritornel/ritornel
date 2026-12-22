//! Fixed clock, deterministic entropy and a small library for `ritornel-history`
//! unit tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use ritornel_source::{Batch, Identifiers, ImportRecord, Span, TrackText};
use ritornel_store::{Clock, Entropy, Error};

use crate::{
    History, Id, LibraryStore, Observations, ServerStore, Today, WriteRequest, ZonePeriodRow,
};

/// 2026-11-15 21:00:00 UTC.
pub(crate) const T0: i64 = 1_794_776_400_000;
pub(crate) const TODAY: Today = Today {
    now_ms: T0,
    year: 2026,
    month: 11,
    date: 20261115,
};

#[derive(Debug)]
pub(crate) struct FixedClock(AtomicI64);

impl FixedClock {
    pub(crate) fn at(now_ms: i64) -> Self {
        Self(AtomicI64::new(now_ms))
    }
}

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Counts up, one a call, in the last bytes it is asked for.
#[derive(Debug, Default)]
pub(crate) struct CountingEntropy(AtomicU64);

impl Entropy for CountingEntropy {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), Error> {
        let count = self.0.fetch_add(1, Ordering::SeqCst).to_le_bytes();
        for (at, byte) in bytes.iter_mut().rev().enumerate() {
            *byte = count.get(at).copied().unwrap_or(0);
        }
        Ok(())
    }
}

pub(crate) fn request(method: &'static str) -> WriteRequest {
    WriteRequest {
        method,
        command: None,
        client: None,
    }
}

/// A library on disk, where a read keeps its snapshot beside a write.
pub(crate) struct Rig {
    pub(crate) library: LibraryStore,
    pub(crate) listener: Id,
    account: Id,
    _dir: tempfile::TempDir,
}

impl Rig {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FixedClock::at(T0));
        let entropy = Arc::new(CountingEntropy::default());
        let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let (server, _) = servers.ensure_identity("desk").unwrap();
        let (library, _) = LibraryStore::create(
            &dir.path().join("library.db"),
            &server,
            request("library.create"),
            |_| String::new(),
            clock,
            entropy,
        )
        .unwrap();
        let account = History::new(&library)
            .ensure_service_account("lastfm", "someone", None)
            .unwrap();
        let listener = library.first_listener().unwrap().unwrap();
        Self {
            library,
            listener,
            account,
            _dir: dir,
        }
    }

    pub(crate) fn history(&self) -> History<'_> {
        History::new(&self.library)
    }

    /// Where the listener was, so that a scrobble has a local date.
    pub(crate) fn live_in(&self, zone: &str) {
        let always = ZonePeriodRow {
            zone_name: zone.to_owned(),
            from_ms: None,
            to_ms: None,
        };
        let asked = request("history.setTimeZones");
        self.history()
            .set_zone_periods(asked, self.listener, None, vec![always], |_| String::new())
            .unwrap();
    }

    /// Takes in one play for each `(at_ms, artist, album, title)`.
    pub(crate) fn play(&self, plays: &[(i64, &str, &str, &str)]) {
        let records = plays
            .iter()
            .map(|&(at_ms, artist, album, title)| ImportRecord {
                source_key: at_ms.to_be_bytes().to_vec(),
                played_at_ms: at_ms,
                track: TrackText {
                    artist: artist.to_owned(),
                    album: Some(album.to_owned()),
                    title: title.to_owned(),
                },
                ids: Identifiers::default(),
                payload_json: "{}".to_owned(),
            });
        let times = || plays.iter().map(|play| play.0);
        let batch = Batch {
            records: records.collect(),
            span: Span {
                from_ms: times().min().unwrap(),
                to_ms: times().max().unwrap() + 1,
            },
            cursor: "{}".to_owned(),
        };
        self.history()
            .ingest(Observations::Imports {
                account: self.account,
                batch: &batch,
                full: false,
            })
            .unwrap();
    }
}

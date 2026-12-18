//! Drive the hub's real link-event handler and sender against a loopback Last.fm.
//! The worker is stepped explicitly so a pause, disconnect or account change can
//! fall exactly between a start and the end of its settling delay.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use ritornel_contract::{CONTRACT_VERSION, Id, RecordingId, TokenRole, TrackId};
use ritornel_engine::{JobState, OsEntropy, ScanSettings, ServerStore, run_scan};
use ritornel_lastfm::fake::FakeLastfm;
use serde_json::{Value, json};

use super::{
    Core, DataDir, Scratch, Session, SetClock, T0, call, call_async, core_on, hello, key, server_at,
};
use crate::lastfm::{CoreScrobbleStore, show_settled};
use crate::session::SessionGrant;

pub(super) struct Hub {
    pub(super) core: Arc<Core>,
    pub(super) dir: Scratch,
    pub(super) clock: Arc<SetClock>,
    pub(super) cli: Arc<Session>,
    pub(super) fake: FakeLastfm,
    pub(super) songs: Vec<Value>,
    /// The key of the next sign-in: each is a command of its own.
    sign_ins: AtomicU8,
}

impl Hub {
    pub(super) fn new() -> Self {
        let fake = FakeLastfm::start("someone", vec![]);
        let clock = Arc::new(SetClock::at(T0));
        let (core, dir) = server_at(&clock, fake.base_url());
        Self::on(core, dir, clock, fake)
    }

    /// As [`Hub::new`], with its `server.db` in the data directory, for a
    /// test that starts a server there after it.
    pub(super) fn on_disk() -> Self {
        let fake = FakeLastfm::start("someone", vec![]);
        let clock = Arc::new(SetClock::at(T0));
        let scratch = Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store = ServerStore::open(&dir.server_db(), clock.clone(), Arc::new(OsEntropy));
        let core = core_on(&clock, &dir, Arc::new(store.unwrap()), fake.base_url());
        Self::on(core, scratch, clock, fake)
    }

    fn on(core: Arc<Core>, dir: Scratch, clock: Arc<SetClock>, fake: FakeLastfm) -> Self {
        let cli = hello(&core, "cli");
        call(&core, &cli, "library.create", key(1)).unwrap();
        let folder = dir.path().join("music");
        std::fs::create_dir(&folder).unwrap();
        for name in ["b.flac", "a.retagged.flac"] {
            let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/audio")
                .join(name);
            std::fs::copy(source, folder.join(name)).unwrap();
        }
        let added = call(
            &core,
            &cli,
            "sources.add",
            json!({"commandId":key(2)["commandId"], "name":"Music", "path":folder}),
        )
        .unwrap();
        call(
            &core,
            &cli,
            "library.scan",
            json!({"commandId":key(3)["commandId"],"sourceId":added["source"]["sourceId"]}),
        )
        .unwrap();
        core.with_library(|server, library| {
            let job = server.claim_job(Id::from_bytes([4; 16])).unwrap().unwrap();
            let row = job.id;
            run_scan(job, server, library, ScanSettings::default()).unwrap();
            server.finish_job(row, JobState::Succeeded, None).unwrap();
        })
        .unwrap();
        let list = call(&core, &cli, "tracks.list", json!({"offset":0,"limit":2})).unwrap();
        let mut songs = list["items"].as_array().unwrap().clone();
        songs.sort_by_key(|row| row["title"] != "Paper Kites");
        assert_eq!(songs.len(), 2, "{list}");
        Self {
            core,
            dir,
            clock,
            cli,
            fake,
            songs,
            sign_ins: AtomicU8::new(0x50),
        }
    }

    pub(super) async fn sign_in(&self) {
        self.sign_in_again(self.sign_ins.fetch_add(1, Ordering::SeqCst))
            .await;
    }

    pub(super) async fn sign_in_again(&self, byte: u8) {
        self.fake.approve_after(0);
        let start = call_async(&self.core, &self.cli, "lastfm.signInStart", json!({}))
            .await
            .unwrap();
        let mut finish = key(byte);
        finish["serviceAuthId"] = start["serviceAuthId"].clone();
        let done = call_async(&self.core, &self.cli, "lastfm.signInFinish", finish)
            .await
            .unwrap();
        assert_eq!(done["account"], "someone");
    }

    pub(super) async fn switch(&self, byte: u8, on: bool) {
        let mut params = key(byte);
        params["on"] = json!(on);
        call_async(&self.core, &self.cli, "lastfm.setScrobbling", params)
            .await
            .unwrap();
    }

    pub(super) fn peer(&self, byte: u8, own: bool) -> Arc<Session> {
        let peer = self
            .core
            .open_link(
                Id::from_bytes([byte; 16]),
                SessionGrant::for_role(TokenRole::Personal),
            )
            .unwrap();
        let hello = json!({
            "kind": "server",
            "name": "Player",
            "version": "1",
            "contractVersion": CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
            "presence": { "hasPlayer": true, "sendsNowPlaying": own, "player": {"status": "paused"} }
        });
        call(&self.core, &peer, "server.hello", hello).unwrap();
        peer
    }

    fn began(&self, peer: &Session, song: usize) {
        let report = json!({
            "topic": "began", "trackId": self.songs[song]["trackId"], "durationMs": 43_100
        });
        call(&self.core, peer, "link.event", report).unwrap();
    }

    fn state(&self, peer: &Session, status: &str, song: Option<usize>) {
        let track = song.map(|index| json!({"trackId": self.songs[index]["trackId"]}));
        let report = json!({"topic": "playback", "state": {
            "status": status, "revision": 1, "positionMs": 0, "volume": 1, "muted": false,
            "track": track, "shuffle": false, "repeat": "off", "queueRevision": 1, "queueLength": 1,
            "output": {"name": "Null", "mode": "shared", "sampleRateHz": 44100, "channels": 2}
        }});
        call(&self.core, peer, "link.event", report).unwrap();
    }

    async fn settle(&self) {
        let settled = Instant::now() + Duration::from_secs(2);
        let lastfm = self.core.lastfm().unwrap();
        let store = CoreScrobbleStore(Arc::clone(&self.core));
        assert!(
            show_settled(
                lastfm,
                &store,
                lastfm.client().ok(),
                || settled,
                &AtomicBool::new(false)
            )
            .await
            .is_none()
        );
    }

    fn titles(&self) -> Vec<String> {
        self.fake
            .now_playing()
            .into_iter()
            .map(|p| p["track"].clone())
            .collect()
    }
}

#[tokio::test]
async fn the_hub_sends_in_start_order_and_cancels_only_the_affected_player() {
    let h = Hub::new();
    h.sign_in().await;
    h.switch(6, true).await;
    let a = h.peer(10, false);
    let b = h.peer(11, false);
    let first = h.songs[0]["title"].as_str().unwrap();
    let second = h.songs[1]["title"].as_str().unwrap();
    h.began(&a, 0);
    h.began(&b, 1);
    h.settle().await;
    assert_eq!(h.titles(), [first, second]);
    h.settle().await;
    assert_eq!(h.titles(), [first, second]);
    let sent = &h.fake.now_playing()[0];
    assert_eq!(sent["artist"], "Moss Arcade");
    assert_eq!(sent["album"], "Tin Weather");
    assert_eq!(sent["duration"], "43");

    h.began(&a, 0);
    h.began(&b, 1);
    h.state(&a, "paused", Some(0));
    h.settle().await;
    assert_eq!(h.titles(), [first, second, second]);
    h.began(&b, 1);
    h.began(&a, 0);
    h.state(&b, "stopped", None);
    h.settle().await;
    assert_eq!(h.titles(), [first, second, second, first]);

    h.began(&b, 1);
    h.began(&a, 0);
    let own = h.peer(10, true);
    h.began(&own, 0);
    h.settle().await;
    assert_eq!(h.titles(), [first, second, second, first, second]);

    let back = h.peer(10, false);
    // A snapshot after report loss can cancel an obsolete start. It never creates a send.
    h.began(&back, 1);
    h.state(&back, "playing", Some(0));
    h.settle().await;
    assert_eq!(h.titles(), [first, second, second, first, second]);
    h.began(&back, 0);
    h.began(&b, 1);
    h.state(&back, "playing", Some(0));
    h.core.close_session(&a);
    h.core.close_session(&own);
    h.core.close_session(&b);
    h.settle().await;
    assert_eq!(h.titles(), [first, second, second, first, second, first]);
}

#[tokio::test]
async fn a_satellite_start_requires_an_enabled_session_and_a_restored_library_must_import_first() {
    let h = Hub::new();
    let desk = h.peer(10, false);
    h.began(&desk, 0);
    h.settle().await;
    h.began(&desk, 0);
    h.sign_in().await;
    h.began(&desk, 0);
    h.settle().await;
    h.switch(6, true).await;
    h.began(&desk, 0);
    h.sign_in().await;
    h.settle().await;
    assert!(h.titles().is_empty());
    h.began(&desk, 0);
    h.switch(7, false).await;
    h.switch(8, true).await;
    h.settle().await;
    assert!(h.titles().is_empty());
    assert!(
        ritornel_engine::backup::hold_sending(&h.dir.path().join("data/library.db"), T0).unwrap()
    );
    let account = h
        .core
        .with_library(|server, library| {
            let account = server
                .service_session(super::SERVICE)
                .unwrap()
                .unwrap()
                .account;
            assert!(
                library
                    .history()
                    .opened_restored(Some(account))
                    .unwrap()
                    .is_some()
            );
            account
        })
        .unwrap();
    h.began(&desk, 0);
    h.settle().await;
    h.core
        .with_library(|_, library| {
            assert!(
                library
                    .history()
                    .release_hold(
                        account,
                        ritornel_source::Span {
                            from_ms: 0,
                            to_ms: i64::MAX,
                        },
                    )
                    .unwrap()
            )
        })
        .unwrap();
    h.settle().await;
    assert!(h.titles().is_empty());
    h.began(&desk, 1);
    h.settle().await;
    assert_eq!(h.titles(), [h.songs[1]["title"].as_str().unwrap()]);
    assert!(h.fake.scrobbled().is_empty());
}

#[tokio::test]
async fn a_start_waits_through_a_busy_session_but_buffering_sign_out_and_refusal_suppress_it() {
    use ritornel_lastfm::fake::SESSION_KEY;
    let h = Hub::new();
    h.sign_in().await;
    h.switch(6, true).await;
    let desk = h.peer(10, false);
    let lastfm = h.core.lastfm().unwrap();
    let store = CoreScrobbleStore(Arc::clone(&h.core));
    h.began(&desk, 0);
    let change = lastfm.hold().await;
    let settled = Instant::now() + Duration::from_secs(2);
    assert!(
        show_settled(
            lastfm,
            &store,
            lastfm.client().ok(),
            || settled,
            &AtomicBool::new(false)
        )
        .await
        .is_some()
    );
    assert!(h.titles().is_empty());
    drop(change);
    h.settle().await;
    assert_eq!(h.titles().len(), 1);
    h.began(&desk, 0);
    h.state(&desk, "buffering", Some(0));
    h.settle().await;
    h.began(&desk, 0);
    call_async(&h.core, &h.cli, "lastfm.signOut", key(12))
        .await
        .unwrap();
    h.settle().await;
    h.sign_in().await;
    h.switch(13, true).await;
    h.began(&desk, 1);
    h.core
        .with_stores(|stores| {
            stores
                .server()
                .refuse_service_session("lastfm", SESSION_KEY)
                .unwrap()
        })
        .unwrap();
    h.settle().await;
    assert_eq!(h.titles().len(), 1);
}

#[tokio::test]
async fn a_playing_snapshot_can_omit_the_track_or_name_its_canonical_appearance() {
    let h = Hub::new();
    h.sign_in().await;
    h.switch(6, true).await;
    let desk = h.peer(10, false);
    let id = |i: usize, field: &str| -> Id {
        let value = h.songs[i][field].clone();
        match field {
            "trackId" => serde_json::from_value::<TrackId>(value).unwrap().into(),
            _ => serde_json::from_value::<RecordingId>(value).unwrap().into(),
        }
    };
    let db = rusqlite::Connection::open(h.dir.path().join("data/library.db")).unwrap();
    // An old queue still names the redirected appearance. The canonical
    // appearance in turn takes its display names from a redirected recording.
    db.execute(
        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT b.id, 'track', a.id, 1
         FROM track a, track b
         WHERE a.public_uuid = ?1 AND b.public_uuid = ?2",
        (id(0, "trackId").as_bytes(), id(1, "trackId").as_bytes()),
    )
    .unwrap();
    db.execute(
        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT b.id, 'recording', a.id, 1
         FROM recording a, recording b
         WHERE a.public_uuid = ?1 AND b.public_uuid = ?2",
        (
            id(1, "recordingId").as_bytes(),
            id(0, "recordingId").as_bytes(),
        ),
    )
    .unwrap();
    db.execute(
        "UPDATE track SET display_title=NULL, display_artist_credit_id=NULL
        WHERE public_uuid=?1",
        [id(0, "trackId").as_bytes()],
    )
    .unwrap();
    for snapshot in [Some(0), None] {
        h.began(&desk, 1);
        h.state(&desk, "playing", snapshot);
        h.settle().await;
    }
    let canonical = h.songs[1]["title"].as_str().unwrap();
    assert_eq!(h.titles(), [canonical, canonical]);
    for update in h.fake.now_playing() {
        assert_eq!(update["artist"], h.songs[1]["artistCredit"]["text"]);
    }
}

#[tokio::test]
async fn shutdown_of_the_local_player_cancels_only_its_start() {
    let h = Hub::new();
    h.sign_in().await;
    h.switch(6, true).await;
    let desk = h.peer(10, false);
    h.began(&desk, 0);
    let lastfm = h.core.lastfm().unwrap();
    let store = CoreScrobbleStore(Arc::clone(&h.core));
    lastfm.began(
        h.core.server_id(),
        serde_json::from_value::<TrackId>(h.songs[1]["trackId"].clone())
            .unwrap()
            .into(),
        40_000,
    );
    let settled = Instant::now() + Duration::from_secs(2);
    assert!(
        show_settled(
            lastfm,
            &store,
            lastfm.client().ok(),
            || settled,
            &AtomicBool::new(true)
        )
        .await
        .is_none()
    );
    assert!(h.titles().is_empty());
    h.core.shutdown_player();
    h.settle().await;
    assert_eq!(h.titles(), [h.songs[0]["title"].as_str().unwrap()]);
}

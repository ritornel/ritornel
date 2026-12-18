//! A scrobble that was never answered, through the hub's real import and
//! sender against a loopback Last.fm.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use ritornel_contract::{AudioAssetId, Id, SourceItemId, TrackId};
use ritornel_engine::{
    LISTEN_RECORD_VERSION, LibraryStore, ListenRecord, Observations, OsEntropy, SendStamps,
    ServerStore,
};
use ritornel_lastfm::fake::FakeScrobble;
use serde_json::json;

use super::now_playing::Hub;
use super::{DataDir, HOUR, MINUTE, SERVICE, T0, call, key, set_zone};
use crate::lastfm::{CoreScrobbleStore, run_sync, scrobble_once};
use crate::{HeldDir, Listen, Server};

const BOOT: Id = Id::from_bytes([0xb0; 16]);

/// Ingests a listen of the hub's first song, played whole from `start`.
fn listen(hub: &Hub, start: i64) {
    listen_to(hub, 0, start);
}

/// Ingests the one listen of the hub's `song`, played whole from `start`.
fn listen_to(hub: &Hub, song: u8, start: i64) {
    let appearance = hub.songs[usize::from(song)]["trackId"].clone();
    let peer = hub.peer(0x70, false);
    let copies = call(
        &hub.core,
        &peer,
        "link.copies",
        json!({ "trackId": appearance }),
    )
    .unwrap();
    let copy = &copies["copies"][0];
    let typed = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
    let appearance: Id = typed(&appearance).parse::<TrackId>().unwrap().into();
    let asset: Id = typed(&copy["audioAssetId"])
        .parse::<AudioAssetId>()
        .unwrap()
        .into();
    let source_item: Id = typed(&copy["sourceItemId"])
        .parse::<SourceItemId>()
        .unwrap()
        .into();
    let played = 43_000;
    hub.core
        .with_library(|_, library| {
            let record = ListenRecord {
                record_version: LISTEN_RECORD_VERSION,
                observation_id: Id::from_bytes([0x71 + song; 16]).into(),
                listener_id: library
                    .history()
                    .default_listener()
                    .unwrap()
                    .unwrap()
                    .into(),
                actor_session_id: None,
                played_on_server_id: hub.core.server_id().into(),
                track_id: appearance.into(),
                audio_asset_id: asset.into(),
                copy_kind: "master".to_owned(),
                player_id: None,
                hardware_kind: None,
                via: None,
                source_item_id: source_item.into(),
                source_revision_number: copy["revision"].as_i64().unwrap(),
                started_at_ms: start,
                zone_name: Some("Europe/Helsinki".to_owned()),
                started_mono_ms: start - T0,
                boot_id: BOOT.into(),
                start_reason: "user_pick".to_owned(),
                continues_observation_id: None,
                start_position_ms: 0,
                track_duration_ms: 43_100,
                played_ms: played,
                heard_ranges: vec![[0, played]],
                heard_ranges_approximate: false,
                max_position_ms: played,
                seek_count: 0,
                pause_count: 0,
                end_position_ms: played,
                end_reason: "finished".to_owned(),
                ended_at_ms: start + played,
                handoff_mono_ms: None,
                ended_mono_ms: Some(start - T0 + played),
                context_kind: "album".to_owned(),
                context_id: None,
                shuffle: false,
                output_name: None,
                platform: None,
            };
            library
                .history()
                .ingest(Observations::Listen {
                    record: &record,
                    stamps: SendStamps {
                        sent_at_ms: start + MINUTE,
                        sent_mono_ms: start - T0 + MINUTE,
                        sent_boot: BOOT,
                    },
                })
                .unwrap();
        })
        .unwrap();
}

/// Runs an import of the whole history, asked for by hand, to its end. The
/// hub's clock is set in the past, so the last fortnight is not enough.
async fn import(hub: &Hub, byte: u8) {
    let mut full = key(byte);
    full["full"] = json!(true);
    call(&hub.core, &hub.cli, "lastfm.sync", full).unwrap();
    let job = hub
        .core
        .with_stores(|stores| stores.server().claim_job(Id::from_bytes([byte; 16])))
        .unwrap()
        .unwrap()
        .unwrap();
    run_sync(&hub.core, job, &Arc::new(AtomicBool::new(false))).await;
}

fn counts(hub: &Hub) -> Vec<(String, i64)> {
    let account = hub
        .core
        .with_stores(|stores| stores.server().service_session(SERVICE))
        .unwrap()
        .unwrap()
        .unwrap()
        .account;
    hub.core
        .with_library(|_, library| library.history().delivery_counts(account).unwrap())
        .unwrap()
}

async fn scrobble(hub: &Hub) {
    let store = CoreScrobbleStore(Arc::clone(&hub.core));
    scrobble_once(hub.core.lastfm().unwrap(), &store, &AtomicBool::new(false)).await;
}

/// A hub with one play that was lost on its way, and when it began.
async fn lost() -> (Hub, i64) {
    let hub = Hub::new();
    hub.sign_in().await;
    hub.switch(0x60, true).await;
    set_zone(&hub.core, &hub.cli);
    let start = T0 + MINUTE;
    hub.clock.set(start + MINUTE);
    listen(&hub, start);
    // Taken to be sent, and lost with the run that took it.
    hub.core
        .with_library(|server, library| {
            let session = server.service_session(SERVICE).unwrap().unwrap();
            let from = session.scrobble_from_ms.unwrap();
            assert_eq!(
                library
                    .history()
                    .plan_deliveries(session.account, from)
                    .unwrap(),
                1
            );
            let due = library
                .history()
                .take_due_deliveries(session.account, from, 50)
                .unwrap();
            assert_eq!(due.len(), 1);
            assert_eq!(library.history().abandon_sending().unwrap(), 1);
        })
        .unwrap();
    (hub, start)
}

#[tokio::test]
async fn a_scrobble_lost_on_its_way_is_sent_again_once_after_an_import_lists_others_without_it() {
    let (hub, start) = lost().await;
    scrobble(&hub).await;
    // An import that lists nothing at all shows nothing.
    import(&hub, 0x61).await;
    scrobble(&hub).await;
    assert!(hub.fake.scrobbled().is_empty());
    assert_eq!(counts(&hub), [("unknown".to_owned(), 1)]);

    // Nor does one that lists fewer than Last.fm counts: what it leaves out
    // may be the play.
    let before = u64::try_from(T0 / 1000).unwrap() - 3_600;
    for (at_s, title) in [(before, "Low Tide"), (before + 600, "High Tide")] {
        hub.fake
            .add([FakeScrobble::new(at_s, "Calla Brandt", "Glasshouse", title)]);
    }
    hub.fake.unlist_at(before + 600);
    import(&hub, 0x64).await;
    scrobble(&hub).await;
    assert!(hub.fake.scrobbled().is_empty());
    assert_eq!(counts(&hub), [("unknown".to_owned(), 1)]);

    hub.fake.remove_at(before + 600);
    import(&hub, 0x62).await;
    scrobble(&hub).await;
    assert_eq!(
        hub.fake
            .scrobbled()
            .iter()
            .map(|sent| i64::try_from(sent.at_s).unwrap())
            .collect::<Vec<_>>(),
        [start / 1000]
    );
    assert_eq!(counts(&hub), [("accepted".to_owned(), 1)]);

    // Its echo joins its play, and nothing more is sent.
    import(&hub, 0x63).await;
    scrobble(&hub).await;
    assert_eq!(hub.fake.scrobbled().len(), 1);
    assert_eq!(counts(&hub), [("accepted".to_owned(), 1)]);
    let plays = call(&hub.core, &hub.cli, "lastfm.report", json!({})).unwrap();
    assert_eq!(plays["echoes"], 1, "{plays}");
}

#[tokio::test]
async fn a_scrobble_to_be_sent_again_is_not_once_the_session_is_refused() {
    let (hub, start) = lost().await;
    let before = u64::try_from(T0 / 1000).unwrap() - 3_600;
    hub.fake.add([FakeScrobble::new(
        before,
        "Calla Brandt",
        "Glasshouse",
        "Low Tide",
    )]);
    // It is to be sent again, and Last.fm refuses the session first.
    import(&hub, 0x61).await;
    hub.core
        .with_stores(|stores| {
            let server = stores.server();
            let key = server.service_session(SERVICE).unwrap().unwrap().key;
            server
                .refuse_service_session(SERVICE, key.expose())
                .unwrap();
        })
        .unwrap();
    import(&hub, 0x62).await;
    // Signed in again, it waits for an import to show it is missing still.
    hub.sign_in_again(0x65).await;
    scrobble(&hub).await;
    assert!(hub.fake.scrobbled().is_empty());
    assert_eq!(counts(&hub), [("unknown".to_owned(), 1)]);
    import(&hub, 0x63).await;
    scrobble(&hub).await;
    assert_eq!(
        hub.fake.scrobbled()[0].at_s,
        u64::try_from(start / 1000).unwrap()
    );
}

#[tokio::test]
async fn restore_hold_stays_while_import_lists_fewer_than_lastfm_counts() {
    let hub = Hub::new();
    hub.sign_in().await;
    hub.switch(0x60, true).await;
    set_zone(&hub.core, &hub.cli);
    let start = T0 + MINUTE;
    hub.clock.set(start + MINUTE);
    listen(&hub, start);
    // The backup was taken after Last.fm took the play, so the restored
    // library still has it waiting.
    assert!(
        ritornel_engine::backup::hold_sending(&hub.dir.path().join("data/library.db"), start)
            .unwrap()
    );
    let held = || {
        hub.core
            .with_library(|server, library| {
                let account = server.service_session(SERVICE).unwrap().unwrap().account;
                library
                    .history()
                    .held_for_import(account)
                    .unwrap()
                    .is_some()
            })
            .unwrap()
    };
    assert!(held());
    // Last.fm counts the play's scrobble and lists it on no page.
    let at_s = u64::try_from(start / 1000).unwrap();
    hub.fake.add([FakeScrobble::new(
        at_s,
        hub.songs[0]["artistCredit"]["text"].as_str().unwrap(),
        "Glasshouse",
        hub.songs[0]["title"].as_str().unwrap(),
    )]);
    hub.fake.unlist_at(at_s);
    import(&hub, 0x61).await;
    scrobble(&hub).await;
    assert!(held(), "a listing cut short released the hold");
    assert!(
        hub.fake.scrobbled().is_empty(),
        "the play was counted twice"
    );

    // Once a listing is whole, the hold goes: here Last.fm has no scrobble
    // of the play after all, so it is sent.
    hub.fake.remove_at(at_s);
    import(&hub, 0x62).await;
    scrobble(&hub).await;
    assert!(!held());
    assert_eq!(hub.fake.scrobbled().len(), 1);
}

#[tokio::test]
async fn restore_hold_stays_when_import_window_ends_before_unsent_play() {
    let hub = Hub::new();
    hub.sign_in().await;
    hub.switch(0x63, true).await;
    set_zone(&hub.core, &hub.cli);
    // Simulate a restored hub whose system clock lags an hour behind the backup
    // and its unsent play by placing both ahead of `SystemTime::now()` (which
    // `LastfmSource` uses as its read upper bound): the full import reads
    // [0, now_s), matching Last.fm's count for that span while stopping before
    // the play's second.
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let play_s = now_s + 3540;
    let play_ms = i64::try_from(play_s * 1000).unwrap();
    let backup_ms = i64::try_from((now_s + 3600) * 1000).unwrap();
    hub.clock.set(play_ms + MINUTE);
    listen(&hub, play_ms);
    assert!(
        ritornel_engine::backup::hold_sending(&hub.dir.path().join("data/library.db"), backup_ms)
            .unwrap()
    );
    let held = || {
        hub.core
            .with_library(|server, library| {
                let account = server.service_session(SERVICE).unwrap().unwrap().account;
                library
                    .history()
                    .held_for_import(account)
                    .unwrap()
                    .is_some()
            })
            .unwrap()
    };
    assert!(held());

    // The pre-restore hub already sent the play to Last.fm at play_s.
    hub.fake.add([FakeScrobble::new(
        play_s,
        hub.songs[0]["artistCredit"]["text"].as_str().unwrap(),
        "Glasshouse",
        hub.songs[0]["title"].as_str().unwrap(),
    )]);

    // Full import at the lagging system clock stops at now_s < play_s.
    import(&hub, 0x64).await;
    assert!(
        held(),
        "an import ending before the unsent play released the hold"
    );
    // Even after the hub clock catches up, the still-held play is not sent.
    hub.clock.set(backup_ms + MINUTE);
    scrobble(&hub).await;
    assert!(
        hub.fake.scrobbled().is_empty(),
        "the play was scrobbled a second time"
    );

    // Once an import covering play_s and backup_ms brings back the echo,
    // releasing the hold reconciles the play as accepted and sends nothing.
    let account = hub
        .core
        .with_library(|server, library| {
            let account = server.service_session(SERVICE).unwrap().unwrap().account;
            let batch = ritornel_source::Batch {
                records: vec![ritornel_source::ImportRecord {
                    source_key: vec![0x73; 32],
                    played_at_ms: play_ms,
                    track: ritornel_source::TrackText {
                        artist: hub.songs[0]["artistCredit"]["text"]
                            .as_str()
                            .unwrap()
                            .to_owned(),
                        album: Some("Glasshouse".to_owned()),
                        title: hub.songs[0]["title"].as_str().unwrap().to_owned(),
                    },
                    ids: ritornel_source::Identifiers::default(),
                    payload_json: "{}".to_owned(),
                }],
                span: ritornel_source::Span {
                    from_ms: 0,
                    to_ms: backup_ms + MINUTE,
                },
                cursor: "{}".to_owned(),
            };
            library
                .history()
                .ingest(Observations::Imports {
                    account,
                    batch: &batch,
                    full: true,
                })
                .unwrap();
            assert!(
                library
                    .history()
                    .release_hold(
                        account,
                        ritornel_source::Span {
                            from_ms: 0,
                            to_ms: backup_ms + MINUTE,
                        },
                    )
                    .unwrap()
            );
            account
        })
        .unwrap();
    assert!(!held());
    scrobble(&hub).await;
    assert!(
        hub.fake.scrobbled().is_empty(),
        "reconciled play must not be scrobbled again"
    );
    let counts = hub
        .core
        .with_library(|_, library| library.history().delivery_counts(account).unwrap())
        .unwrap();
    assert_eq!(counts, vec![("accepted".to_owned(), 1)]);
}

/// Only `library.db` is put back, beside the `server.db` in use: plays the
/// hub sent after the backup wait in it again, under names Last.fm's may no
/// longer match.
#[tokio::test]
async fn library_restored_alone_never_sends_plays_from_before_the_restore() {
    let hub = Hub::on_disk();
    hub.sign_in().await;
    hub.switch(0x60, true).await;
    set_zone(&hub.core, &hub.cli);
    let start = T0 + MINUTE;
    for (song, at) in [(0, start), (1, start + 5 * MINUTE)] {
        hub.clock.set(at + MINUTE);
        listen_to(&hub, song, at);
    }
    let edited: TrackId = serde_json::from_value(hub.songs[1]["trackId"].clone()).unwrap();
    hub.clock.set(start + 10 * MINUTE);

    let Hub {
        core,
        cli,
        dir,
        clock,
        ..
    } = hub;
    let root = dir.path().join("data");
    let backup = dir.path().join("library-backup.db");
    ritornel_engine::backup::copy_database(&root.join("library.db"), &backup).unwrap();
    assert!(ritornel_engine::backup::hold_sending(&backup, start + 10 * MINUTE).unwrap());
    drop((core, cli));
    for log in ["library.db-wal", "library.db-shm"] {
        let _ = std::fs::remove_file(root.join(log));
    }
    std::fs::rename(&backup, root.join("library.db")).unwrap();

    let place = DataDir::prepare(root.clone()).unwrap().place().unwrap();
    let store =
        || ServerStore::open(&root.join("server.db"), clock.clone(), Arc::new(OsEntropy)).unwrap();
    let session = || store().service_session(SERVICE).unwrap().unwrap();
    let start_server = async || {
        let dir = HeldDir::take(root.clone())
            .unwrap()
            .on_machine(|| Some("a test's machine".to_owned()));
        Server::start(dir, Listen::on_port(0), clock.clone(), Arc::new(OsEntropy)).await
    };
    let before = session().scrobble_from_ms.unwrap();
    assert!(before <= start);

    // A start that fails as it stamps the library has turned scrobbling off
    // already, and the next one finds the library as new as it did.
    let sql = |statement: &str| {
        let library = rusqlite::Connection::open(root.join("library.db")).unwrap();
        library.execute_batch(statement).unwrap();
    };
    sql("CREATE TRIGGER cut_off BEFORE UPDATE ON library_setting
         BEGIN SELECT RAISE(ABORT, 'cut off'); END");
    assert!(start_server().await.is_err());
    assert_eq!(session().scrobble_from_ms, None);
    sql("DROP TRIGGER cut_off");
    start_server().await.unwrap().stop().await.unwrap();

    // Turned on again, it scrobbles from then on. A title edited since, or
    // one Last.fm corrected, leaves nothing to tell a sent play by when the
    // hold goes, and neither play is sent again.
    let account = session().account;
    clock.set(start + HOUR);
    let on = store().set_scrobbling(SERVICE, Some(&place)).unwrap();
    let from = on.unwrap().scrobble_from_ms.unwrap();
    assert_eq!(from, start + HOUR);
    let (identity, _) = store().ensure_identity("desk").unwrap();
    let library = LibraryStore::open(
        &root.join("library.db"),
        identity.server_id,
        clock.clone(),
        Arc::new(OsEntropy),
    )
    .unwrap();
    library
        .set_metadata_edit(
            ritornel_engine::WriteRequest {
                method: "catalog.edit",
                command: None,
                client: None,
            },
            ritornel_engine::EntityKind::TrackAppearance,
            edited.into(),
            "title",
            "Another Title",
        )
        .unwrap();
    let history = library.history();
    let held = history.held_for_import(account).unwrap().unwrap();
    assert!(held.since_ms.is_some());
    assert!(
        history
            .release_hold(
                account,
                ritornel_source::Span {
                    from_ms: 0,
                    to_ms: i64::MAX,
                },
            )
            .unwrap()
    );
    assert_eq!(history.plan_deliveries(account, from).unwrap(), 0);
    // From when it was turned on before the restore, both would be.
    assert_eq!(history.plan_deliveries(account, before).unwrap(), 2);
}

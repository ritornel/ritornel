//! A satellite's `server.db` carried from v0.1 to this version by
//! `ritornel-migrate`, as a cutover does, comes back linked to its hub.
//!
//! No v0.1 server runs here, so the satellite's state is written back into
//! v0.1's schema first: what its link and its outbox hold, which is what
//! the cutover must keep.

use ritornel_migrate::server_db::{V01Server, import_satellite};

use super::*;

/// v0.1's `server.db` schema after its six migrations.
const V01_SCHEMA: &str =
    include_str!("../../../../../crates/ritornel-migrate/tests/fixtures/v01_server.sql");

/// v0.1's server migrations and their checksums, as its ledger keeps them.
const V01_MIGRATIONS: [(&str, &str); 6] = [
    (
        "0001_server",
        "dcd8fce9c43a2974357d2bcb8f016bde876f16f86ec8437e2786de62803ae0c7",
    ),
    (
        "0002_hub_link",
        "dd4608c7904bfdcf0e97bd4fef1a83f0f77051bb90189b6a7e9dccd467984cdb",
    ),
    (
        "0003_transcode_cache",
        "6d3ebee8a3899432d24eb529c7e10fa14a0945e4a3259a65d030c64443a44dab",
    ),
    (
        "0004_session_permissions",
        "932cbd123e4d7bba619aa88c22613c5d6b3170ae62fdbdafe80cf253b7efc523",
    ),
    (
        "0005_multi_player",
        "5bacdc73b7ca8be387f8004234788156fc06d54475a67debad1e3f873a14afb5",
    ),
    (
        "0006_portable_sync",
        "2bda51e08b29521a249794dc486f4e057ad7bade0b392540e16d855ee258b1d1",
    ),
];

/// Keeps a copy of every listen the satellite's outbox lets go, in a table
/// of its own beside it.
fn keep_delivered(scratch: &Scratch) {
    rusqlite::Connection::open(scratch.data_dir("desk").join("server.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE delivered AS SELECT * FROM observation_outbox WHERE 0;
             CREATE TRIGGER keep_delivered BEFORE DELETE ON observation_outbox
             BEGIN
               INSERT INTO delivered SELECT * FROM observation_outbox WHERE id = OLD.id;
             END;",
        )
        .unwrap();
}

/// Writes the stopped satellite's link, sessions, player and delivered
/// listens into a v0.1 `server.db` at `v01`. Each delivered listen waits
/// again, as one whose acknowledgement was lost would, beside a copy of it
/// under a new ID that the hub has never seen.
fn as_v01(scratch: &Scratch, v01: &Path) {
    let db = rusqlite::Connection::open(v01).unwrap();
    db.execute_batch(V01_SCHEMA).unwrap();
    for (version, (name, checksum)) in (1..).zip(V01_MIGRATIONS) {
        db.execute(
            "INSERT INTO schema_migration (version, name, checksum, applied_at_ms)
             VALUES (?1, ?2, unhex(?3), 0)",
            rusqlite::params![version, name, checksum],
        )
        .unwrap();
    }
    db.execute(
        "ATTACH DATABASE ?1 AS v02",
        [scratch.data_dir("desk").join("server.db").to_str().unwrap()],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO server_identity
           (id, server_id, signing_key, public_key, name, role, library_id, created_at_ms)
         SELECT id, server_uuid, secret_signing_key, public_key, name, role, library_uuid,
                created_at_ms
         FROM v02.server_identity;
         INSERT INTO server_setting (id, key, value_json)
         SELECT id, key, value_json FROM v02.server_setting;
         INSERT INTO session
           (id, public_id, subject_kind, label, listener_pid, kind, token_hash,
            media_token_hash, created_at_ms, revoked_at_ms, peer_server_pid, peer_public_key,
            role, permissions_json)
         SELECT id, public_uuid, actor_kind, label, listener_uuid, 'full', secret_token_hash,
                secret_media_token_hash, created_at_ms, revoked_at_ms, peer_server_uuid,
                peer_public_key, role, permissions_json
         FROM v02.session;
         INSERT INTO server_setting (key, value_json)
         SELECT 'local_credential_session_id', id FROM v02.session
         WHERE is_local_owner = 1 AND revoked_at_ms IS NULL;
         INSERT INTO hub_link
           (id, hub_server_id, hub_public_key, hub_name, library_id, hub_epoch, routes_json,
            token, linked_at_ms)
         SELECT id, hub_server_uuid, hub_public_key, hub_name, library_uuid, hub_epoch,
                routes_json, secret_token, linked_at_ms
         FROM v02.hub_link;
         INSERT INTO queue_entry
           (id, player_pid, public_id, appearance_pid, position, shuffle_position,
            context_kind, context_ref, added_by_session_id, failed_reason, added_at_ms)
         SELECT id, player_uuid, public_uuid, appearance_uuid, position, shuffle_position,
                context_kind, context_uuid, added_by_session_id, failed_reason, added_at_ms
         FROM v02.queue_entry;
         INSERT INTO playback_session
           (id, player_pid, queue_revision, state_revision, current_entry_id, position_ms,
            resume_listen_pid, volume, muted, shuffle, repeat, listener_pid, updated_at_ms)
         SELECT id, player_uuid, queue_revision, state_revision, current_entry_id, position_ms,
                resume_listen_uuid, volume, muted, shuffle, repeat, listener_uuid, updated_at_ms
         FROM v02.playback_session;
         CREATE TEMP VIEW waiting AS
           SELECT listen_uuid AS listen_id, * FROM v02.delivered
           UNION ALL
           SELECT randomblob(16) AS listen_id, * FROM v02.delivered;
         INSERT INTO listen_staging
           (listen_id, queue_entry_pid, listener_pid, actor_session_id, played_on_server_pid,
            player_pid, appearance_pid, asset_pid, copy_kind, device_kind, via,
            source_item_pid, source_revision_no, started_at_utc_ms, zone_name,
            started_mono_ms, boot_id, start_reason, continues_listen_id, start_position_ms,
            track_duration_ms, ms_played, heard_ranges_json, heard_ranges_approximate,
            max_position_ms, seek_count, pause_count, context_kind, context_ref, shuffle,
            checkpoint_position_ms, checkpoint_at_ms, checkpoint_mono_ms, end_position_ms,
            end_reason, ended_at_utc_ms, ended_mono_ms)
         SELECT listen_id, queue_entry_uuid, listener_uuid, actor_session_id,
                played_on_server_uuid, player_uuid, appearance_uuid, asset_uuid, copy_kind,
                CASE WHEN hardware_kind <> 'headphones' THEN hardware_kind END,
                CASE WHEN via IN ('app', 'web', 'cast', 'connect', 'airplay', 'upnp', 'other')
                     THEN via END,
                source_item_uuid, source_revision_no, started_at_ms, zone_name,
                started_mono_ms, boot_uuid, start_reason, continues_listen_uuid,
                start_position_ms, track_duration_ms, ms_played, heard_ranges_json,
                heard_ranges_approximate, max_position_ms, seek_count, pause_count,
                context_kind, context_uuid, shuffle, checkpoint_position_ms, checkpoint_at_ms,
                checkpoint_mono_ms, end_position_ms, end_reason, ended_at_ms, ended_mono_ms
         FROM waiting;
         INSERT INTO outbox (kind, dedupe_key, attempts, next_attempt_at_ms, created_at_ms)
         SELECT 'history.ingest', listen_id, 0, 0, 0 FROM listen_staging;",
    )
    .unwrap();
}

/// The satellite's v0.1 `server.db`, imported, takes its place: its link
/// reaches the hub without pairing again, and of its waiting listens the
/// hub takes the one it has not seen and not again the one it has.
#[tokio::test(flavor = "multi_thread")]
async fn imported_satellite_delivers_its_outbox_once() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, _hub_client, desk, mut desk_client) = linked_player(&scratch).await;
        keep_delivered(&scratch);
        let ids = song_ids(&desk_client.call::<ListOpen>(&songs()).await.unwrap().rows);
        play_to_the_end(&mut desk_client, PlaySource::Tracks { ids: vec![ids[0]] }).await;
        delivered(&scratch).await;
        let satellite = desk.server_id();
        assert_eq!(at_hub(&scratch, satellite).len(), 1);
        drop(desk_client);
        desk.stop().await.unwrap();

        let cutover = tempfile::Builder::new()
            .prefix("ritornel-cutover-")
            .tempdir()
            .unwrap();
        let (v01, v02) = (cutover.path().join("v01.db"), cutover.path().join("v02.db"));
        as_v01(&scratch, &v01);
        let ledger = import_satellite(&V01Server::open(&v01).unwrap(), &v02).unwrap();
        assert_eq!(ledger.rows("outbox", Some("observation_outbox")), 2);
        let desk_db = scratch.data_dir("desk").join("server.db");
        for sidecar in ["-wal", "-shm"] {
            let mut path = desk_db.clone().into_os_string();
            path.push(sidecar);
            assert!(
                !Path::new(&path).exists(),
                "the stopped satellite left {path:?}"
            );
        }
        std::fs::rename(&v02, &desk_db).unwrap();
        assert_eq!(waiting(&scratch), 2);

        let desk = start_playing_with(&scratch, "desk", 100, None).await;
        assert_eq!(desk.server_id(), satellite);
        delivered(&scratch).await;
        let mut taken = at_hub(&scratch, satellite);
        assert_eq!(taken.len(), 2);
        taken.sort();
        taken.dedup();
        assert_eq!(taken.len(), 2);
    })
    .await;
}

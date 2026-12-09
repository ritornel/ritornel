//! What the unit tests share.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use ritornel_engine::{Id, OsEntropy, ServerStore, SystemClock};

use crate::Bounds;
use crate::data_dir::DataDir;
use crate::dispatch::{Core, CoreServices, Stores};

/// A PNG of one pixel.
pub(crate) const PNG: [u8; 70] = [
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x64, 0x60, 0xf8, 0x5f,
    0x0f, 0x00, 0x02, 0x87, 0x01, 0x80, 0xeb, 0x47, 0xba, 0x92, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// A core on a database in memory, and the directory it reports on.
pub(crate) fn core() -> (Arc<Core>, Scratch) {
    core_with(CoreServices::default())
}

/// Gives the core a player on the null output, which opens nothing
/// until a track is played.
pub(crate) fn with_player(core: &Core) {
    use ritornel_playback::{LocalAudioBackend, Output};
    with_output(core, LocalAudioBackend::new(Output::Null { speed: 1 }));
}

/// Gives the core a player on `output`, restored from where the last one
/// left off.
pub(crate) fn with_output(core: &Core, output: ritornel_playback::LocalAudioBackend) {
    use ritornel_playback::{Player, PlayerSetup, SystemTimekeeper};
    let player = core
        .with_stores(|stores| {
            let setup = PlayerSetup {
                server_id: core.server_id(),
                player_id: core.server_id(),
                device: None,
                platform: Some(ritornel_playback::current_platform()),
                run: Id::from_bytes([0xb0; 16]),
                clock: Arc::new(SystemClock),
                timekeeper: Arc::new(SystemTimekeeper),
                entropy: Arc::new(OsEntropy),
                checkpoint_every_ms: ritornel_playback::CHECKPOINT_EVERY_MS,
                close_output_after_ms: ritornel_playback::CLOSE_OUTPUT_AFTER_MS,
            };
            Player::restore(setup, Box::new(output), stores.server(), None)
        })
        .unwrap()
        .unwrap()
        .0;
    core.set_player(player);
}

/// As [`core`], wiring caller-provided [`CoreServices`] at construction time.
pub(crate) fn core_with(services: CoreServices) -> (Arc<Core>, Scratch) {
    core_with_clock(services, Arc::new(SystemClock))
}

pub(crate) fn core_with_clock(
    mut services: CoreServices,
    clock: Arc<dyn ritornel_engine::Clock>,
) -> (Arc<Core>, Scratch) {
    let scratch = Scratch::new();
    let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
    let store = ServerStore::open_in_memory(Arc::clone(&clock), Arc::new(OsEntropy)).unwrap();
    let (identity, issued) = store.ensure_identity("desk").unwrap();
    let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
    services.bounds = Bounds {
        max_sessions: 4,
        ..services.bounds
    };
    let core = Core::new(
        Stores::new(store, None),
        &identity,
        &dir,
        verifier,
        clock,
        Arc::new(OsEntropy),
        services,
    )
    .unwrap();
    (core, scratch)
}

/// A directory that is removed when the test ends.
#[derive(Debug)]
pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub(crate) fn new() -> Self {
        let path = tempfile::Builder::new()
            .prefix("ritornel-server-unit-")
            .tempdir()
            .unwrap()
            .keep();
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An environment that holds exactly `variables`.
pub(crate) fn env(variables: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let variables: Vec<(String, OsString)> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
        .collect();
    move |wanted| {
        variables
            .iter()
            .find(|(name, _)| name == wanted)
            .map(|(_, value)| value.clone())
    }
}

/// A clock a test sets.
#[derive(Debug)]
pub(crate) struct SetClock(std::sync::atomic::AtomicI64);

impl SetClock {
    pub(crate) fn at(now_ms: i64) -> Self {
        Self(std::sync::atomic::AtomicI64::new(now_ms))
    }

    pub(crate) fn set(&self, now_ms: i64) {
        self.0.store(now_ms, Ordering::SeqCst);
    }
}

impl ritornel_engine::Clock for SetClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Puts `to` for `from` in the one stored result of `method` in the
/// `library.db` at `db_path`, as a newer server or a damaged file might
/// have left it. The trigger that keeps a stored result as it was written
/// is set aside for this change alone.
pub(crate) fn rewrite_stored_result(db_path: &Path, method: &str, from: &str, to: &str) {
    const GUARD: &str = "library_revision_identity";
    let mut db = rusqlite::Connection::open(db_path).unwrap();
    let tx = db.transaction().unwrap();
    let guard: String = tx
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = ?1",
            [GUARD],
            |row| row.get(0),
        )
        .unwrap();
    tx.execute_batch(&format!("DROP TRIGGER {GUARD}")).unwrap();
    let sql = "UPDATE library_revision SET result_json = replace(result_json, ?2, ?3)
               WHERE method = ?1 AND instr(result_json, ?2) > 0";
    assert_eq!(
        tx.execute(sql, (method, from, to)).unwrap(),
        1,
        "{method}: {from}"
    );
    tx.execute_batch(&guard).unwrap();
    tx.commit().unwrap();
}

/// Stages a closed listen, due at `now_ms`, in the `server.db` at `db_path`.
pub(crate) fn stage_closed(db_path: &Path, listen_id: Id, now_ms: i64) {
    let server_id = Id::from_bytes([1; 16]);
    let listener = Id::from_bytes([2; 16]);
    let appearance = Id::from_bytes([3; 16]);
    let asset = Id::from_bytes([4; 16]);
    let source_item = Id::from_bytes([5; 16]);
    let boot = Id::from_bytes([6; 16]);
    // Staged directly via SQL, using the real schema.
    let db = rusqlite::Connection::open(db_path).unwrap();
    db.execute(
        "INSERT INTO observation_outbox (
            observation_uuid, listener_uuid, played_on_server_uuid, player_uuid, track_uuid,
            audio_asset_uuid,
            copy_kind, source_item_uuid, source_revision_number, started_at_ms, zone_name,
            started_mono_ms, boot_uuid, start_reason, start_position_ms, track_duration_ms,
            played_ms, heard_ranges_json, heard_ranges_approximate, max_position_ms,
            seek_count, pause_count, context_kind, shuffle,
            checkpoint_at_ms, checkpoint_position_ms, checkpoint_mono_ms,
            end_position_ms, end_reason, ended_at_ms, ended_mono_ms,
            next_attempt_at_ms, queued_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?3, ?4, ?5, 'master', ?6, 1, ?7, 'UTC', 1000, ?8, 'user_pick', 0, 180000,
            120000, '[[0,120000]]', 0, 120000, 0, 0, 'manual', 0,
            ?9, 120000, 121000, 120000, 'finished', ?9, 121000,
            ?9, ?9
         )",
        rusqlite::params![
            listen_id.as_bytes().as_slice(),
            listener.as_bytes().as_slice(),
            server_id.as_bytes().as_slice(),
            appearance.as_bytes().as_slice(),
            asset.as_bytes().as_slice(),
            source_item.as_bytes().as_slice(),
            now_ms,
            boot.as_bytes().as_slice(),
            now_ms + 120_000,
        ],
    )
    .unwrap();
}

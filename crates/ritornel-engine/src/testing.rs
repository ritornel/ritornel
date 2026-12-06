//! A fixed clock and a predictable source of bytes, for the tests.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};

use crate::{Clock, Entropy, Error};

/// Stops a scoped test thread before it is joined, even if the test panics.
pub(crate) struct StopOnDrop<'a>(pub(crate) &'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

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

/// Numbers drawn from a seed, the same on every run, for the stress tests.
#[derive(Debug)]
pub(crate) struct Draws(u64);

impl Draws {
    pub(crate) fn seeded(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    /// A number from 0 up to, not including, `n`.
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % n.max(1)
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

/// Stereo of `frames` frames at 24 bits and `rate`, a WAV file.
pub(crate) fn hi_res_wav(rate: u32, frames: u32) -> Vec<u8> {
    let data = frames * 6;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    for word in [1_u16, 2] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 6).to_le_bytes());
    for word in [6_u16, 24] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for frame in 0..frames {
        let wave = (f64::from(frame) * 0.02).sin() * 2_000_000.0;
        let [a, b, c, _] = (wave as i32).to_le_bytes();
        bytes.extend_from_slice(&[a, b, c, a, b, c]);
    }
    bytes
}

/// Makes `connection`, an empty database, the saved library at schema 9,
/// with rows in every table that records who said them.
pub(crate) fn library_at_schema_nine(connection: &mut rusqlite::Connection) {
    in_place(connection, 2);
    connection
        .execute_batch(include_str!(
            "../../ritornel-migrate/tests/fixtures/library/0002.sql"
        ))
        .unwrap();
    in_place(connection, 9);
    connection
        .execute_batch(include_str!(
            "../../ritornel-migrate/tests/fixtures/library/0009.sql"
        ))
        .unwrap();
}

/// Makes `connection`, an empty database, the saved library at schema 10,
/// with a listen heard at each of two servers' players.
pub(crate) fn library_at_schema_ten(connection: &mut rusqlite::Connection) {
    library_at_schema_nine(connection);
    in_place(connection, 10);
    connection
        .execute_batch(include_str!(
            "../../ritornel-migrate/tests/fixtures/library/0010.sql"
        ))
        .unwrap();
}

/// Makes `connection`, an empty database, the saved library at schema 11,
/// with files scanned before their ReplayGain was kept.
pub(crate) fn library_at_schema_eleven(connection: &mut rusqlite::Connection) {
    library_at_schema_ten(connection);
    in_place(connection, 11);
    connection
        .execute_batch(include_str!(
            "../../ritornel-migrate/tests/fixtures/library/0011.sql"
        ))
        .unwrap();
}

/// Makes `connection`, an empty database, the saved library at schema 12,
/// with a portable sync player, unmanaged row, run, action, and device log.
pub(crate) fn library_at_schema_twelve(connection: &mut rusqlite::Connection) {
    library_at_schema_eleven(connection);
    in_place(connection, 12);
    connection
        .execute_batch(include_str!(
            "../../ritornel-migrate/tests/fixtures/library/0012.sql"
        ))
        .unwrap();
}

/// Brings `connection` through the first `upto` of the migrations a library
/// had before `v0.2`.
pub(crate) fn in_place(connection: &mut rusqlite::Connection, upto: usize) {
    ritornel_migrate::library_db::in_place(connection, upto).unwrap();
}

/// The `library.db` in `dir` that the cutover imports from the `v0.1`
/// library `build` makes in an empty database beside it.
pub(crate) fn imported(
    dir: &std::path::Path,
    build: impl FnOnce(&mut rusqlite::Connection),
) -> std::path::PathBuf {
    let v01 = dir.join("v01-library.db");
    build(&mut rusqlite::Connection::open(&v01).unwrap());
    import(&v01)
}

/// The `library.db` beside the `v0.1` library at `v01` that the cutover
/// imports from it.
pub(crate) fn import(v01: &std::path::Path) -> std::path::PathBuf {
    let library = v01.with_file_name("library.db");
    ritornel_migrate::library_db::import(v01, &library).unwrap();
    library
}

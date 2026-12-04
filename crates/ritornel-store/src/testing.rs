//! Deterministic clock, entropy, and saved-schema helpers for `ritornel-store` unit tests.

use std::sync::atomic::{AtomicI64, AtomicU8, Ordering};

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

/// Makes `connection`, an empty database, the saved library at schema 9,
/// with rows in every table that records who said them.
pub(crate) fn library_at_schema_nine(connection: &mut rusqlite::Connection) {
    use crate::migrate::{LIBRARY, run};
    let clock = FixedClock::at(1_794_780_000_000);
    run(connection, &LIBRARY[..2], &clock).unwrap();
    connection
        .execute_batch(include_str!("../../ritornel-engine/saved/library/0002.sql"))
        .unwrap();
    run(connection, &LIBRARY[..9], &clock).unwrap();
    connection
        .execute_batch(include_str!("../../ritornel-engine/saved/library/0009.sql"))
        .unwrap();
}

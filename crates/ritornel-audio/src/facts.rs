//! File size and modification time recorded by scans and verified on read.

use std::time::UNIX_EPOCH;

/// Modification time in whole milliseconds since the Unix epoch, or 0 before it.
pub fn mtime_ms(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// What the library last read of a file: the size and time a rescan
/// compares to decide that a file is unchanged. A file is played or
/// transcoded under the identity the scan gave it only while it still has both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFacts {
    /// Its length in bytes, tags included.
    pub size_bytes: u64,
    /// Its modification time, as the scan reads it.
    pub mtime_ms: i64,
}

impl FileFacts {
    /// What a file's metadata says of it now, as the scan reads it.
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            size_bytes: metadata.len(),
            mtime_ms: mtime_ms(metadata),
        }
    }
}

//! Positional file reads on Unix.

use std::fs::File;

/// Reads into `buffer` from `at` in `file`, leaving no place of its own.
pub fn read_at(file: &File, buffer: &mut [u8], at: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buffer, at)
}

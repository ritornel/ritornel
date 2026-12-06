//! Positional file reads on Windows.

use std::fs::File;

/// Reads into `buffer` from `at` in `file`. Windows moves the file's own
/// place too, which nothing else reads.
pub fn read_at(file: &File, buffer: &mut [u8], at: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buffer, at)
}

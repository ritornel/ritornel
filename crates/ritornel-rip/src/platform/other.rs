//! Systems whose drives are not driven yet.

use super::Found;
use crate::drive::{Drive, Fault};
use crate::toc::DiscToc;

fn refused<T>() -> Result<T, Fault> {
    Err(Fault::Refused(
        "CD drives are only read on macOS so far".to_owned(),
    ))
}

/// Every drive, with its disc if it holds one.
pub fn drives() -> Vec<Found> {
    Vec::new()
}

/// The table of contents of the disc in a drive.
pub fn toc(_disc: &str) -> Result<DiscToc, Fault> {
    refused()
}

/// Lets go of a disc and opens the drive.
pub fn eject(_disc: &str) -> Result<(), Fault> {
    refused()
}

pub fn open(_disc: &str) -> Result<Box<dyn Drive>, Fault> {
    refused()
}

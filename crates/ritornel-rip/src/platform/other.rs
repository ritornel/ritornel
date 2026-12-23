//! Systems whose drives are not driven yet.

use crate::drive::{Drive, Fault, Model};

/// The drives with a disc in them, each by the name `open` takes.
pub fn drives() -> Vec<(String, Model)> {
    Vec::new()
}

pub fn open(_name: &str) -> Result<Box<dyn Drive>, Fault> {
    Err(Fault::Refused(
        "CD drives are only read on macOS so far".to_owned(),
    ))
}

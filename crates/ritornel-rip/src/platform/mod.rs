//! The real drives, one file for each system.

use std::time::{Duration, Instant};

use crate::drive::{Drive, Fault, Model};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::{drives, eject, open, toc};

#[cfg(not(target_os = "macos"))]
mod other;
#[cfg(not(target_os = "macos"))]
pub use other::{drives, eject, open, toc};

/// Whether this system's drives can be read.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

/// A drive, and the name of the disc in it, which [`open`] takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub model: Model,
    pub disc: Option<String>,
}

/// How long a drive has to be ready.
const SPIN_UP: Duration = Duration::from_secs(60);

/// Opens the disc in a drive of this model, waiting for one that is not ready:
/// a drive that takes its power from the computer may drop off as it spins
/// up, and be back with its disc some seconds later. `waiting` is asked now
/// and then whether to go on.
pub fn open_when_ready(
    model: &Model,
    mut waiting: impl FnMut() -> bool,
) -> Result<Box<dyn Drive>, Fault> {
    let began = Instant::now();
    loop {
        // It may come back under another name.
        let disc = drives()
            .into_iter()
            .find(|drive| drive.model == *model)
            .and_then(|drive| drive.disc);
        let opened = disc.map_or(Err(Fault::Gone), |disc| open(&disc));
        match opened {
            Err(Fault::Unreadable | Fault::Gone) if began.elapsed() < SPIN_UP && waiting() => {
                std::thread::sleep(Duration::from_secs(1));
            }
            opened => return opened,
        }
    }
}

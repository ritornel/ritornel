//! Platform-specific child process spawning for external encoders.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as system;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as system;

pub(crate) use system::{aac_command, encoder_command, spawn_hidden, spawn_in_background};

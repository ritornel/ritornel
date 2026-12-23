//! Platform-specific program lookup and child process spawning for external encoders.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as system;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as system;

pub(crate) use system::{encoder_command, hide, spawn_hidden, spawn_in_background};

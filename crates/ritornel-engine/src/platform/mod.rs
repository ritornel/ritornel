//! Test-only filesystem helpers that differ across operating systems.

pub(crate) use ritornel_audio::platform::folders::{link_file, link_folder, set_listable};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as system;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as system;

pub(crate) use system::{mode_of, seal};

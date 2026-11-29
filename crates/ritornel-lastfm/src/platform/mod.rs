//! Everything that differs from one system to another, behind one set of
//! plain functions. The rest of the plugin never names a system: there is
//! no `cfg` of an operating system outside this module.
//!
//! Unix has a file of its own (`unix.rs`). A system without one takes the
//! fallback whole.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as system;

#[cfg(not(unix))]
use fallback as system;

pub(crate) use system::check_private;
#[cfg(test)]
pub(crate) use system::close_to_others;

/// The plain behaviour, for what a system has no code of its own for.
#[allow(dead_code, reason = "each system takes only what it lacks")]
mod fallback {
    use std::path::Path;

    /// On Windows, file privacy comes from the per-user `%LOCALAPPDATA%`
    /// directory rather than custom per-file ACLs.
    pub(crate) fn check_private(_path: &Path, _meta: &std::fs::Metadata) -> Result<(), String> {
        Ok(())
    }

    /// Makes the file at `path` one only its owner may read: nothing to do
    /// where there are no Unix modes.
    #[cfg(test)]
    pub(crate) fn close_to_others(_path: &Path) {}
}

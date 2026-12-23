//! Everything that differs from one system to another, behind one set of
//! plain functions. There is no `cfg` of an operating system outside this
//! module.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::others_can_read;

/// On Windows, file privacy comes from the per-user `%LOCALAPPDATA%` directory
/// rather than custom per-file ACLs.
#[cfg(not(unix))]
pub(crate) fn others_can_read(_: &std::fs::Metadata) -> bool {
    false
}

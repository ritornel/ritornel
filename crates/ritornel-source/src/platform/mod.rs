//! Everything that differs from one system to another, behind one set of
//! plain functions. There is no `cfg` of an operating system outside this
//! module.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::open_to_others;

/// On Windows a file is as private as the folder it is in, and its own access
/// rules are not looked at. The default data directory is in the user's
/// `%LOCALAPPDATA%`, which is private to them. Another one may not be.
#[cfg(not(unix))]
pub(crate) fn open_to_others(_: &std::fs::Metadata) -> bool {
    false
}

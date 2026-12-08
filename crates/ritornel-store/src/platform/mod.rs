//! Operating-system helpers for `ritornel-store`. All `#[cfg(unix)]` /
//! non-Unix branches stay confined here.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::private_folder;
#[cfg(unix)]
pub(crate) use unix::{ensure_owner_only, sync_dir};

#[cfg(not(unix))]
mod other;
#[cfg(not(unix))]
pub use other::private_folder;
#[cfg(not(unix))]
pub(crate) use other::{ensure_owner_only, sync_dir};

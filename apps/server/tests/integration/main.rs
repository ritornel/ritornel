//! Integration tests for `ritornel-server`.
//!
//! Kept in one integration test binary so Cargo links it once rather than
//! once per file.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

#[cfg(feature = "transcode")]
mod abx;
mod attribution;
mod backup_online;
mod conformance_record;
mod contract;
#[cfg(feature = "portable-sync")]
mod devices;
#[cfg(feature = "upnp")]
mod external_players;
mod launch;
mod link;
mod lists;
#[cfg(not(feature = "portable-sync"))]
mod no_devices;
mod observability;
mod pages;
mod playback;
mod process;
#[cfg(feature = "lastfm")]
mod restore_diff;
mod ticket;
#[path = "../../../../fixtures/support/tone.rs"]
mod tone;
mod watch;

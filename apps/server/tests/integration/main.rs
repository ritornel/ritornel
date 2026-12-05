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

mod attribution;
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
mod ticket;
#[cfg(any(feature = "upnp", feature = "lastfm"))]
#[path = "../../../../fixtures/support/tone.rs"]
mod tone;
mod watch;

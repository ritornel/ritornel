//! What the client does with everything a server and a network can do to it:
//! replies and events in any order, a connection lost at any point and made
//! again, waits that would never end, and frames it does not know.
//!
//! Each test is a script played against a server in the test's hands
//! ([`server`]), and ends with exactly what the client is left holding.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod held;
mod server;

mod frames;
mod lost;
mod reconnected;
mod recorded;
mod replies;
mod waits;

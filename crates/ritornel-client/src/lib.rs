//! Rust client for the contract, plus find, start and stop of a local
//! server. Every Rust program that talks to a server does it through this
//! crate: `ritornelctl`, the desktop's shell, and the contract tests.
//!
//! - [`Client`] is a connection: typed RPC calls via [`Client::call`], and the
//!   events the server sends. It runs over a real socket
//!   ([`Client::connect`]) or over a pair of channels in memory
//!   ([`Client::over_memory`]), and encodes every frame as JSON on both.
//! - [`idempotency_key`] makes the ID a command is sent with.
//! - [`local`] finds the server on this machine through `server.json`.
//! - [`launch`] starts one when none is running, and stops it again: the
//!   desktop's launcher.
//! - [`descriptor`], [`health`], [`ticket`] and [`get`] are the HTTP routes.
//!
//! The client never opens a database: it does not contain the code to
//! (docs/internals/server.md, "Decisions").

// Tests may unwrap and index. Everything else is held to the workspace's
// lints, which CI denies.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

// Nothing here logs through `log`. The dependency is what compiles the
// TRACE lines out of the WebSocket library: see Cargo.toml.
use log as _;

mod client;
mod command;
mod credential;
mod error;
mod http;
pub mod launch;
pub mod local;
mod platform;
pub mod record;
#[cfg(test)]
mod testing;
mod transport;

pub use client::{Client, EventError, EventReceiver, WholeList};
pub use command::idempotency_key;
pub use credential::Credential;
pub use error::{Error, NotRunning};
pub use http::{
    Answer, Connection, Ranged, Stream, descriptor, get, get_media, get_media_over, get_over,
    health, post, post_over, set_tcp_keepalive, ticket,
};
/// The wire types, so that a program needs only this crate to use them.
pub use ritornel_contract as contract;

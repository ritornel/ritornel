//! Hub-side discovery, control and media delivery for external network players.
mod stream;
pub mod upnp;
pub use stream::{StreamTokens, hub_lan_ip_for};
pub mod discovery;
#[cfg(test)]
mod mock;
pub mod renderer;
#[cfg(test)]
mod stream_tests;

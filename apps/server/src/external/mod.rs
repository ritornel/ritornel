//! Hub-side discovery, control and media delivery for external network players.

pub(crate) mod discovery;
pub(crate) mod renderer;
mod stream;
pub(crate) mod upnp;

pub(crate) use stream::StreamTokens;

#[cfg(test)]
pub(crate) mod mock;
#[cfg(test)]
mod stream_tests;

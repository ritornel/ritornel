//! `ritornel-server`: config, lock, listener, and routing from contract calls
//! to engine methods. The binary is a thin `main` over this library, so
//! contract tests can run a real listener inside the test process.
//!
//! A run takes a data directory and its lock ([`HeldDir`]), then starts a
//! [`Server`]: it opens `server.db` through the engine, and `library.db` if
//! it is a library's hub, listens on loopback, says where it is in
//! `server.json`, and answers the contract until it is asked to stop. See
//! "Process lifecycle" and "Data directory" in docs/internals/server.md, and
//! docs/internals/contract.md.
//!
//! The dispatcher (`dispatch`) takes a decoded frame and a session and knows
//! nothing of transports. The socket (`listener`) and the in-memory
//! transport for embedded clients and tests (`memory`) are thin codecs over it.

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

#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
mod admission;
mod artwork;
mod awake;
mod backup;
mod bounds;
mod cli;
mod config;
mod covers;
mod credential;
mod crediting;
mod data_dir;
#[cfg(feature = "portable-sync")]
pub(crate) mod devices;
#[cfg(feature = "discs")]
mod discs;
#[cfg(feature = "discs")]
pub(crate) mod discs_store;
mod dispatch;
mod error;
#[cfg(feature = "upnp")]
pub(crate) mod external;
mod hub_catalog;
#[cfg(all(feature = "invent", feature = "musicbrainz"))]
mod identify;
mod identifying;
mod imports;
#[cfg(feature = "invent")]
mod invent;
mod jobs;
mod lastfm;
mod library;
mod link;
mod listener;
mod lock;
mod logs;
mod masters;
mod media;
#[cfg(feature = "media-session")]
mod media_session;
mod memory;
mod outbox;
mod platform;
mod playback;
mod preparing;
mod provider_hints;
mod providers;
mod reconciler;
mod search_warm;
mod serve;
mod server;
mod server_json;
mod service;
mod session;
#[cfg(feature = "musicbrainz")]
mod shared_reads;
#[cfg(test)]
mod testing;
mod ticket;
mod tls;
mod transport;
mod uplink;
mod watch;

pub use bounds::{
    Bounds, HEADER_WAIT, HUB_CALL_WAIT, MAX_CONNECTIONS, MAX_SESSIONS, PREPARING_DELAY, STOP_GRACE,
    TICKET_LIFE,
};
pub use cli::run;
pub use config::{
    ConfigError, Identification, Listen, Lookups, MusicBrainzServer, Origin, Origins,
    RippingConfig, TranscodeConfig,
};
pub use covers::{ArtistKeys, ArtworkRun};
pub use crediting::DiscogsRun;
pub use data_dir::HeldDir;
#[cfg(feature = "mtp")]
pub use devices::SystemMtp;
#[cfg(feature = "portable-sync")]
pub use devices::{DevicesRun, MtpHost, SystemVolumes, VolumeHost};
#[cfg(all(feature = "portable-sync", any(test, feature = "test-hooks")))]
pub use devices::{RunHook, RunPoint};
#[cfg(feature = "discs")]
pub use discs::DiscsRun;
#[cfg(all(feature = "discs", any(test, feature = "test-hooks")))]
pub use discs::Image;
pub use dispatch::{LocalMediaKey, NoCover};
pub use error::{EXIT_FAILED, EXIT_IN_USE, EXIT_USAGE, Error};
pub use jobs::Run;
pub use lastfm::LastfmRun;
pub use playback::PlaybackRun;
pub use providers::CredentialVariables;
/// How the program reads an environment variable. It is passed in, so that a
/// test can say what the environment holds without changing its own.
pub use ritornel_contract::local::Env;
/// The outputs a player can render through, and the host-side audio gate.
pub use ritornel_playback::{HostAudio, Output};
pub use server::Server;
pub use watch::WatchRun;

/// Ends the process where a crash test asked, as a crash there would: at
/// once, with nothing saved or cleaned up. The fail points are set through
/// `RITORNEL_TEST_*` variables, which only a build with the `test-hooks`
/// feature reads (see `serve::apply_test_hooks`).
#[cfg(any(test, feature = "test-hooks"))]
fn fail_point() -> ! {
    tracing::warn!("stopping at a fail point, as a crash would");
    std::process::abort()
}

/// What the integration tests use to stand in for a satellite and for the
/// network between it and its hub. Nothing else calls these.
#[cfg(any(test, feature = "test-hooks"))]
pub mod test_support {
    use crate::{link, tls};

    /// Opens a TLS connection to the hub at `address` and checks that it holds
    /// the identity key `key`, as a satellite does before it sends anything of
    /// its link. The integration tests use it to stand in for a satellite.
    pub async fn dial_hub(
        address: std::net::SocketAddr,
        key: [u8; 32],
    ) -> Result<impl ritornel_client::Stream, String> {
        tls::dial(address, key, link::CONNECT_WAIT)
            .await
            .map_err(|error| error.to_string())
    }

    /// The handshake of [`dial_hub`], on a connection to the hub already made:
    /// for a test that holds a connection open before it begins.
    pub async fn handshake_with_hub(
        tcp: tokio::net::TcpStream,
        key: [u8; 32],
    ) -> Result<impl ritornel_client::Stream, String> {
        tls::handshake(tcp, key)
            .await
            .map_err(|error| error.to_string())
    }

    /// The TLS a hub whose identity key is made from `seed` answers with. The
    /// integration tests' relay presents it to stand between a satellite and
    /// its hub and read what passes.
    pub fn hub_tls(seed: [u8; 32]) -> Result<tokio_rustls::TlsAcceptor, String> {
        tls::acceptor(std::sync::Arc::new(ritornel_engine::Signer::from_seed(
            seed,
        )))
        .map_err(|error| error.to_string())
    }
}

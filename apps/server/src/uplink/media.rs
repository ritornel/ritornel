//! The connections a satellite keeps open to its hub for media, so that a
//! wall of covers does not pay for a TLS handshake each. See "Hub and
//! satellites" in docs/internals/linking.md.

use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use ritornel_client::{Answer, Connection, Error};

use super::Uplink;

/// The most connections kept open between requests: as many as a page asks
/// covers on at once. The hub closes one that asks nothing for its
/// `header_wait`.
const MAX_IDLE: usize = 6;

/// The connections open and waiting for another request, all to one address
/// of the hub and with one token of the link's.
#[derive(Debug, Default)]
pub(super) struct Pool(Mutex<Idle>);

#[derive(Debug, Default)]
struct Idle {
    /// How often the pool has been emptied: a connection lent before that is
    /// not taken back after.
    emptied: u64,
    route: Option<SocketAddr>,
    connections: Vec<Connection>,
}

/// A connection lent out for one request.
#[derive(Debug)]
struct Lent {
    connection: Connection,
    route: SocketAddr,
    emptied: u64,
}

impl Pool {
    fn lock(&self) -> MutexGuard<'_, Idle> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets go of every connection kept, and of those lent once they are
    /// done with.
    pub(super) fn empty(&self) {
        let mut idle = self.lock();
        idle.emptied += 1;
        idle.connections.clear();
    }

    /// The connection to `route` used last, if one is still open.
    fn take(&self, route: SocketAddr) -> Option<Lent> {
        let mut idle = self.lock();
        if idle.route != Some(route) {
            idle.connections.clear();
        }
        idle.connections.retain(|kept| !kept.is_closed());
        let connection = idle.connections.pop()?;
        let emptied = idle.emptied;
        Some(Lent {
            connection,
            route,
            emptied,
        })
    }

    /// Keeps a connection whose request was answered whole.
    fn keep(&self, lent: Lent) {
        let mut idle = self.lock();
        if idle.emptied != lent.emptied {
            return;
        }
        if idle.route != Some(lent.route) {
            idle.connections.clear();
            idle.route = Some(lent.route);
        }
        if idle.connections.len() < MAX_IDLE {
            idle.connections.push(lent.connection);
        }
    }
}

impl Uplink {
    /// Fetches `GET <path>` from the hub on a connection kept open from an
    /// earlier request, or on a new one, over TLS pinned to the hub's key at
    /// the route where the hub last answered.
    pub(crate) async fn get_media(&self, path: &str, max_bytes: usize) -> Result<Answer, String> {
        let route = self
            .route()
            .filter(|_| !self.ended())
            .ok_or_else(|| "the link has no route to the hub".to_owned())?;
        if let Some(mut kept) = self.media.take(route) {
            let credential = self.credential();
            let answer = kept
                .connection
                .get_media(path, Some(&credential), max_bytes)
                .await;
            match answer {
                Ok(answer) => {
                    self.media.keep(kept);
                    return Ok(answer);
                }
                // The hub closed it, or the network it was made on has gone,
                // and so have those beside it.
                Err(Error::Transport(_)) => self.media.empty(),
                Err(error) => return Err(error.to_string()),
            }
        }
        let emptied = self.media.lock().emptied;
        let credential = self.credential();
        let stream = self.dial(route).await?;
        let mut made = Lent {
            connection: Connection::over(stream, route)
                .await
                .map_err(|error| error.to_string())?,
            route,
            emptied,
        };
        let answer = made
            .connection
            .get_media(path, Some(&credential), max_bytes)
            .await
            .map_err(|error| error.to_string())?;
        self.media.keep(made);
        Ok(answer)
    }
}

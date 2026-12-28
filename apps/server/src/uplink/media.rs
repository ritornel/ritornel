//! The connections a satellite keeps open to its hub for media, so that a
//! wall of covers does not pay for a TLS handshake each, nor a master for one
//! for each part of it. See "Hub and
//! satellites" in docs/internals/linking.md.

use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use ritornel_client::{Answer, Connection, Error, Ranged};

use super::Uplink;

/// The most connections kept open between requests: as many as a page asks
/// covers on at once. The hub closes one that asks nothing for its
/// `header_wait`.
const MAX_IDLE: usize = 6;

/// The connections open and waiting for another request, all to one address
/// of the hub and with one token of the link's: it is emptied as either
/// changes.
#[derive(Debug, Default)]
pub(super) struct Pool(Mutex<Idle>);

#[derive(Debug, Default)]
struct Idle {
    /// How often the pool has been emptied: what was asked before that takes
    /// nothing from it after, and gives nothing back.
    emptied: u64,
    connections: Vec<Connection>,
}

/// Where a request goes: the hub's address, and the pool as it was when that
/// was it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    route: SocketAddr,
    emptied: u64,
}

/// A connection lent out for one request.
#[derive(Debug)]
struct Lent {
    connection: Connection,
    emptied: u64,
    /// Whether it was kept from an earlier request.
    kept: bool,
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

    /// The connection used last, if one is still open and the pool has not
    /// been emptied since `place` was read.
    fn take(&self, place: Place) -> Option<Lent> {
        let mut idle = self.lock();
        if idle.emptied != place.emptied {
            return None;
        }
        idle.connections.retain(|kept| !kept.is_closed());
        Some(Lent {
            connection: idle.connections.pop()?,
            emptied: place.emptied,
            kept: true,
        })
    }

    /// Keeps a connection whose request was answered whole.
    fn keep(&self, lent: Lent) {
        let mut idle = self.lock();
        if idle.emptied == lent.emptied && idle.connections.len() < MAX_IDLE {
            idle.connections.push(lent.connection);
        }
    }

    #[cfg(test)]
    pub(super) fn emptied_for_test(&self) -> u64 {
        self.lock().emptied
    }
}

/// Part of a master, its bytes still to be read, and the connection it comes
/// on.
#[derive(Debug)]
pub(crate) struct MediaRange {
    pub(crate) body: Ranged,
    on: Lent,
}

impl Uplink {
    /// Fetches `GET <path>` from the hub on a connection kept open from an
    /// earlier request, or on a new one, over TLS pinned to the hub's key at
    /// the route where the hub last answered.
    pub(crate) async fn get_media(&self, path: &str, max_bytes: usize) -> Result<Answer, Error> {
        let mut on = self.media_connection().await?;
        let credential = self.credential();
        let mut answer = on
            .connection
            .get_media(path, Some(&credential), max_bytes)
            .await;
        if self.was_stale(&on, &answer) {
            on = self.media_connection().await?;
            answer = on
                .connection
                .get_media(path, Some(&credential), max_bytes)
                .await;
        }
        let answer = self.replied(answer)?;
        self.media.keep(on);
        Ok(answer)
    }

    /// As [`get_media`](Self::get_media), for the bytes `range` of a master,
    /// which are read from what it returns. Its connection is kept once they
    /// have been, with [`done_with`](Self::done_with).
    pub(crate) async fn get_media_range(
        &self,
        path: &str,
        range: std::ops::Range<u64>,
    ) -> Result<MediaRange, Error> {
        let mut on = self.media_connection().await?;
        let credential = self.credential();
        let mut body = on
            .connection
            .get_range(path, &credential, range.clone())
            .await;
        if self.was_stale(&on, &body) {
            on = self.media_connection().await?;
            body = on.connection.get_range(path, &credential, range).await;
        }
        let body = self.replied(body)?;
        Ok(MediaRange { body, on })
    }

    /// Keeps the connection of a range read to its end.
    pub(crate) fn done_with(&self, range: MediaRange) {
        self.media.keep(range.on);
    }

    /// Where media is asked for now. The route is changed and the pool emptied
    /// with `reach` held, so the two are read as one: a connection is never
    /// kept as one to a route it was not made on.
    fn media_place(&self) -> Option<Place> {
        let reach = super::lock(&self.reach);
        let route = super::route_of(&reach).filter(|_| !self.ended())?;
        let emptied = self.media.lock().emptied;
        Some(Place { route, emptied })
    }

    /// A connection to the hub for one request, kept from an earlier one or
    /// made now.
    async fn media_connection(&self) -> Result<Lent, Error> {
        let place = self
            .media_place()
            .ok_or_else(|| Error::Transport("the link has no route to the hub".to_owned()))?;
        if let Some(kept) = self.media.take(place) {
            return Ok(kept);
        }
        let stream = self.dial(place.route).await.map_err(Error::Transport)?;
        Ok(Lent {
            connection: Connection::over(stream, place.route).await?,
            emptied: place.emptied,
            kept: false,
        })
    }

    /// Whether a kept connection was asked on that the hub had closed, or that
    /// went with the network it was made on. Those kept beside it have too, and
    /// are let go.
    fn was_stale<T>(&self, on: &Lent, answer: &Result<T, Error>) -> bool {
        let stale = on.kept && matches!(answer, Err(Error::Transport(_)));
        if stale {
            self.media.empty();
        }
        stale
    }
}

#[cfg(test)]
mod tests {
    use super::super::wait_tests::uplink;
    use super::*;

    /// A connection as one made at `place` is lent.
    async fn lent(place: Place) -> Lent {
        let (near, far) = tokio::io::duplex(64);
        // Open for as long as the test.
        std::mem::forget(far);
        Lent {
            connection: Connection::over(near, place.route).await.unwrap(),
            emptied: place.emptied,
            kept: false,
        }
    }

    #[tokio::test]
    async fn picture_is_asked_for_at_a_size_that_the_hub_serves() {
        let uplink = uplink();
        let says = |image_sizes: &[u32]| {
            uplink.answered_for_test(crate::uplink::HubInfo {
                image_sizes: image_sizes.to_vec(),
                ..crate::uplink::wait_tests::hub_info()
            });
        };
        // It has said nothing yet, and then says that it serves none.
        assert_eq!(uplink.served_size(2048), 2048);
        says(&[]);
        assert_eq!(uplink.served_size(2048), 2048);
        // In no order, one is larger than any that this version knows, and none is as
        // small as is wanted.
        says(&[1536, 128, 4096, 1024]);
        let sizes = [(2048, 1536), (1024, 1024), (512, 128), (64, 64)];
        for (wanted, served) in sizes {
            assert_eq!(uplink.served_size(wanted), served);
        }
        uplink.lost_for_test("away");
        assert_eq!(uplink.served_size(2048), 1536);
    }

    /// A cover or a part of a master that comes shows the hub answering, as any
    /// other reply does, and so does its refusal of one.
    #[tokio::test]
    async fn media_reply_is_counted() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let uplink = uplink();
        let route = SocketAddr::from(([127, 0, 0, 1], 1));
        let info = crate::uplink::wait_tests::hub_info();
        uplink.answered(Some((route.to_string(), route)), Some(info));
        let place = uplink.media_place().unwrap();
        let part =
            "206 Partial Content\r\ncontent-range: bytes 0-1/2\r\ncontent-length: 2\r\n\r\nok";
        let none = "404 Not Found\r\ncontent-length: 0\r\n\r\n";
        for (says, cover) in [(none, true), (part, false), (none, false)] {
            let (near, mut far) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                let mut asked = Vec::new();
                while !asked.ends_with(b"\r\n\r\n") {
                    asked.push(far.read_u8().await.unwrap());
                }
                let reply = format!("HTTP/1.1 {says}");
                far.write_all(reply.as_bytes()).await.unwrap();
                std::future::pending::<()>().await;
            });
            uplink.media.empty();
            let emptied = uplink.media.lock().emptied;
            uplink.media.keep(Lent {
                connection: Connection::over(near, place.route).await.unwrap(),
                emptied,
                kept: false,
            });
            let heard = uplink.heard();
            if cover {
                let _ = uplink.get_media("/v1/images/a/128", 64).await;
            } else {
                let _ = uplink.get_media_range("/v1/audio/a", 0..2).await;
            }
            assert_eq!(uplink.heard(), heard + 1, "{says}");
        }
    }

    #[tokio::test]
    async fn a_connection_made_on_a_route_since_changed_is_not_kept_and_evicts_none() {
        let uplink = uplink();
        let at = |uplink: &Uplink, port: u16| {
            let address = SocketAddr::from(([127, 0, 0, 1], port));
            uplink.answered(
                Some((address.to_string(), address)),
                Some(crate::uplink::wait_tests::hub_info()),
            );
            uplink.media_place().unwrap()
        };
        assert_eq!(uplink.media_place(), None);
        let first = at(&uplink, 1);
        uplink.media.keep(lent(first).await);
        // Answered there again, it is kept.
        assert_eq!(at(&uplink, 1), first);
        assert_eq!(uplink.media.lock().connections.len(), 1);

        // The route changes as a request is under way on the first, and one
        // is made on the second before that is done with.
        let second = at(&uplink, 2);
        assert_ne!(first.emptied, second.emptied);
        uplink.media.keep(lent(second).await);
        uplink.media.keep(lent(first).await);
        assert_eq!(uplink.media.lock().connections.len(), 1);
        // Nor does one that read its place before take one made since.
        assert!(uplink.media.take(first).is_none());
        assert!(uplink.media.take(second).is_some());

        uplink.end();
        assert_eq!(uplink.media_place(), None);
    }
}

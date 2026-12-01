//! The HTTP side of the contract: the routes that are not the socket.

use std::net::SocketAddr;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HOST, HeaderValue, RANGE,
};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use ritornel_contract::route::{self, Health};
use ritornel_contract::{PublicDescriptor, SocketTicket};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use crate::error::transport;
use crate::{Credential, Error};

/// A connection already made to a server, over which a request or the
/// socket is sent: a TCP stream, or something the caller wrapped around
/// one, such as a TLS session it has checked. The `*_over` functions and
/// [`Client::connect_over`](crate::Client::connect_over) take one, so a
/// caller that must check who is at the other end before anything is sent
/// does so first, and this crate needs no TLS of its own.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Stream for T {}

/// The largest body the client reads from one of these routes. What they
/// answer is small, and something else might be answering.
const MAX_BODY_BYTES: usize = 64 * 1024;

/// A local connection, upgrade, or HTTP exchange should answer promptly.
const IO_WAIT: Duration = Duration::from_secs(10);

pub(crate) async fn within_deadline<T>(
    operation: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::time::timeout(IO_WAIT, operation)
        .await
        .map_err(|_| transport("timed out waiting for the server"))?
}

pub(crate) async fn connect(endpoint: SocketAddr) -> Result<TcpStream, Error> {
    within_deadline(async { TcpStream::connect(endpoint).await.map_err(transport) }).await
}

/// A connection already made to a server, kept open from one request to the
/// next. One whose request failed is in an unknown state and is dropped.
#[derive(Debug)]
pub struct Connection {
    sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    endpoint: SocketAddr,
}

impl Connection {
    /// Speaks HTTP over a stream already made to `endpoint`. Nothing has been
    /// sent on it yet.
    pub async fn over(stream: impl Stream, endpoint: SocketAddr) -> Result<Self, Error> {
        within_deadline(Self::handshake(stream, endpoint)).await
    }

    async fn handshake(stream: impl Stream, endpoint: SocketAddr) -> Result<Self, Error> {
        let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(transport)?;
        // The connection does its reading and writing here, and ends when the
        // sender is dropped.
        tokio::spawn(connection);
        Ok(Self { sender, endpoint })
    }

    /// Whether the server has closed it, as far as is known here.
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }

    /// Sends `GET <path>` as [`get_media`] does, and reads an answer of up to
    /// `max_bytes`.
    pub async fn get_media(
        &mut self,
        path: &str,
        credential: Option<&Credential>,
        max_bytes: usize,
    ) -> Result<Answer, Error> {
        within_deadline(self.exchange(Method::GET, path, credential, None, max_bytes)).await
    }

    /// Asks for the bytes `range` of `GET <path>`, which are then read from
    /// what it returns. A server that does not take ranges answers with the
    /// whole from its first byte, which [`Ranged::is_whole`] says.
    pub async fn get_range(
        &mut self,
        path: &str,
        credential: &Credential,
        range: std::ops::Range<u64>,
    ) -> Result<Ranged, Error> {
        within_deadline(async {
            let last = range.end.saturating_sub(1);
            let request = self
                .request(Method::GET, path, Some(credential))?
                .header(RANGE, format!("bytes={}-{last}", range.start))
                .body(Full::new(Bytes::new()))
                .map_err(transport)?;
            let response = self.send(request).await?;
            let unexpected = |what: &str| Error::Protocol(format!("GET {path} {what}"));
            let header = |name| response.headers().get(name)?.to_str().ok();
            let length = header(CONTENT_LENGTH).and_then(|length| length.parse::<u64>().ok());
            let (whole, total) = match response.status() {
                StatusCode::PARTIAL_CONTENT => header(CONTENT_RANGE)
                    .and_then(content_range)
                    .filter(|(sent, _)| *sent == range)
                    .map(|(_, total)| (false, total))
                    .ok_or_else(|| unexpected("answered with another range"))?,
                StatusCode::OK => {
                    let total = length.ok_or_else(|| unexpected("did not say its length"))?;
                    (true, total)
                }
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    return Err(Error::Refused {
                        status: response.status().as_u16(),
                    });
                }
                other => {
                    let status = other.as_u16();
                    return Err(unexpected(&format!("was answered with HTTP {status}")));
                }
            };
            Ok(Ranged {
                whole,
                total,
                body: response.into_body(),
            })
        })
        .await
    }

    /// Sends one request, with the credential if there is one and a JSON body
    /// if there is one, and returns whatever came back, read whole.
    async fn exchange(
        &mut self,
        method: Method,
        path: &str,
        credential: Option<&Credential>,
        json: Option<Vec<u8>>,
        max_bytes: usize,
    ) -> Result<Answer, Error> {
        let mut request = self.request(method.clone(), path, credential)?;
        if json.is_some() {
            request = request.header(CONTENT_TYPE, "application/json");
        }
        let request = request
            .body(Full::new(Bytes::from(json.unwrap_or_default())))
            .map_err(transport)?;
        let response = self.send(request).await?;
        let status = response.status().as_u16();
        let body = Limited::new(response.into_body(), max_bytes)
            .collect()
            .await
            .map_err(|_| {
                Error::Protocol(format!(
                    "the answer to {method} {path} was cut off or too long"
                ))
            })?
            .to_bytes()
            .to_vec();
        Ok(Answer { status, body })
    }

    /// A request to this connection's server, with the credential if there is
    /// one.
    fn request(
        &self,
        method: Method,
        path: &str,
        credential: Option<&Credential>,
    ) -> Result<hyper::http::request::Builder, Error> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, self.endpoint.to_string());
        if let Some(credential) = credential {
            request = request.header(AUTHORIZATION, authorization(credential)?);
        }
        Ok(request)
    }

    /// Sends a request once the one before it is done with.
    async fn send(
        &mut self,
        request: Request<Full<Bytes>>,
    ) -> Result<hyper::Response<hyper::body::Incoming>, Error> {
        self.sender.ready().await.map_err(transport)?;
        self.sender.send_request(request).await.map_err(transport)
    }
}

/// What a request for a range was answered with, its bytes still to be read.
#[derive(Debug)]
pub struct Ranged {
    whole: bool,
    total: u64,
    body: hyper::body::Incoming,
}

impl Ranged {
    /// Whether its bytes are the whole from its beginning, and not the range
    /// asked for.
    pub fn is_whole(&self) -> bool {
        self.whole
    }

    /// How long the whole is.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Its next bytes, or none once all have been read. It gives up when none
    /// has come for 30 seconds.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
        loop {
            let frame = tokio::time::timeout(DOWNLOAD_IDLE, self.body.frame())
                .await
                .map_err(|_| transport("the download stalled"))?;
            let Some(frame) = frame else { return Ok(None) };
            if let Ok(data) = frame.map_err(transport)?.into_data() {
                return Ok(Some(data));
            }
        }
    }
}

/// What a `Content-Range` says: the bytes sent, and how long the whole is.
fn content_range(value: &str) -> Option<(std::ops::Range<u64>, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let last: u64 = last.parse().ok()?;
    Some((
        first.parse().ok()?..last.checked_add(1)?,
        total.parse().ok()?,
    ))
}

/// What a request was answered with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// The HTTP status.
    pub status: u16,
    /// The body.
    pub body: Vec<u8>,
}

/// Sends `GET <path>` to `endpoint`, with the credential if there is one,
/// and returns whatever came back.
pub async fn get(
    endpoint: SocketAddr,
    path: &str,
    credential: Option<&Credential>,
) -> Result<Answer, Error> {
    get_over(connect(endpoint).await?, endpoint, path, credential).await
}

/// As [`get`], over a connection that is already made to `endpoint`.
/// Nothing has been sent on it yet, and the request is the first thing
/// that is.
pub async fn get_over(
    stream: impl Stream,
    endpoint: SocketAddr,
    path: &str,
    credential: Option<&Credential>,
) -> Result<Answer, Error> {
    send(
        stream,
        endpoint,
        Method::GET,
        path,
        credential,
        None,
        MAX_BODY_BYTES,
    )
    .await
}

/// Sends `GET <path>` to `endpoint` as [`get`] does, and reads an answer of
/// up to `max_bytes`: for media, such as a cover, which may be larger than
/// what the other routes answer.
pub async fn get_media(
    endpoint: SocketAddr,
    path: &str,
    credential: Option<&Credential>,
    max_bytes: usize,
) -> Result<Answer, Error> {
    get_media_over(
        connect(endpoint).await?,
        endpoint,
        path,
        credential,
        max_bytes,
    )
    .await
}

/// As [`get_media`], over a connection that is already made to `endpoint`.
pub async fn get_media_over(
    stream: impl Stream,
    endpoint: SocketAddr,
    path: &str,
    credential: Option<&Credential>,
    max_bytes: usize,
) -> Result<Answer, Error> {
    send(
        stream,
        endpoint,
        Method::GET,
        path,
        credential,
        None,
        max_bytes,
    )
    .await
}

/// Sends `POST <path>` to `endpoint` with `body` as JSON, with the
/// credential if there is one, and returns whatever came back.
pub async fn post(
    endpoint: SocketAddr,
    path: &str,
    credential: Option<&Credential>,
    body: &impl serde::Serialize,
) -> Result<Answer, Error> {
    let body = serde_json::to_vec(body)
        .map_err(|error| Error::Protocol(format!("a body for POST {path}: {error}")))?;
    post_bytes_over(connect(endpoint).await?, endpoint, path, credential, body).await
}

/// As [`post`], over a connection that is already made to `endpoint`.
pub async fn post_over(
    stream: impl Stream,
    endpoint: SocketAddr,
    path: &str,
    credential: Option<&Credential>,
    body: &impl serde::Serialize,
) -> Result<Answer, Error> {
    let body = serde_json::to_vec(body)
        .map_err(|error| Error::Protocol(format!("a body for POST {path}: {error}")))?;
    post_bytes_over(stream, endpoint, path, credential, body).await
}

async fn post_bytes_over(
    stream: impl Stream,
    endpoint: SocketAddr,
    path: &str,
    credential: Option<&Credential>,
    body: Vec<u8>,
) -> Result<Answer, Error> {
    send(
        stream,
        endpoint,
        Method::POST,
        path,
        credential,
        Some(body),
        MAX_BODY_BYTES,
    )
    .await
}

/// How long a download may go without a byte before it is given up.
const DOWNLOAD_IDLE: Duration = Duration::from_secs(30);

/// Sends one request on a connection that is already made, with the
/// credential if there is one and a JSON body if there is one, and returns
/// whatever came back. Nothing has been sent on the connection yet.
async fn send(
    stream: impl Stream,
    endpoint: SocketAddr,
    method: Method,
    path: &str,
    credential: Option<&Credential>,
    json: Option<Vec<u8>>,
    max_bytes: usize,
) -> Result<Answer, Error> {
    within_deadline(async {
        Connection::handshake(stream, endpoint)
            .await?
            .exchange(method, path, credential, json, max_bytes)
            .await
    })
    .await
}

/// The `Authorization` header that carries a credential. It is marked
/// sensitive, so the HTTP library keeps it out of what it prints.
pub(crate) fn authorization(credential: &Credential) -> Result<HeaderValue, Error> {
    let mut value = HeaderValue::from_str(&format!("Bearer {}", credential.expose()))
        // A token the server issued is hex digits. This one is not, so no
        // server issued it.
        .map_err(|_| Error::Refused { status: 401 })?;
    value.set_sensitive(true);
    Ok(value)
}

/// Reads the body of a route that answered 200 as the type the contract
/// gives it.
fn read<T: serde::de::DeserializeOwned>(path: &str, answer: &Answer) -> Result<T, Error> {
    match StatusCode::from_u16(answer.status) {
        Ok(StatusCode::OK) => serde_json::from_slice(&answer.body)
            .map_err(|error| Error::Protocol(format!("the answer to GET {path}: {error}"))),
        Ok(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => Err(Error::Refused {
            status: answer.status,
        }),
        _ => Err(Error::Protocol(format!(
            "GET {path} was answered with HTTP {}",
            answer.status
        ))),
    }
}

/// Asks whatever listens at `endpoint` for its public descriptor. It needs
/// no credential, so a client can check which server answered before it
/// sends one.
pub async fn descriptor(endpoint: SocketAddr) -> Result<PublicDescriptor, Error> {
    read(
        route::DESCRIPTOR,
        &get(endpoint, route::DESCRIPTOR, None).await?,
    )
}

/// Asks the server at `endpoint` whether it is up.
pub async fn health(endpoint: SocketAddr, credential: &Credential) -> Result<Health, Error> {
    read(
        route::HEALTH,
        &get(endpoint, route::HEALTH, Some(credential)).await?,
    )
}

/// Trades the credential for a ticket that opens one socket of the server
/// at `endpoint`: `POST /v1/ticket`. A program asks for one on behalf of
/// something that cannot send the credential itself, as the desktop's
/// shell does for its page.
///
/// The credential is sent to whatever listens at `endpoint`.
/// [`LocalServer::ticket`](crate::local::LocalServer::ticket) makes sure
/// that is the server, and this does not.
pub async fn ticket(endpoint: SocketAddr, credential: &Credential) -> Result<SocketTicket, Error> {
    let stream = connect(endpoint).await?;
    ticket_over(stream, endpoint, credential).await
}

/// As [`ticket`], over a connection that is already made. Nothing has been
/// sent on it yet, and the credential is the first thing that is.
pub(crate) async fn ticket_over(
    stream: impl Stream,
    endpoint: SocketAddr,
    credential: &Credential,
) -> Result<SocketTicket, Error> {
    let answer = send(
        stream,
        endpoint,
        Method::POST,
        route::TICKET,
        Some(credential),
        None,
        MAX_BODY_BYTES,
    )
    .await?;
    let path = route::TICKET;
    match StatusCode::from_u16(answer.status) {
        // Why a body could not be read is not passed on: the reason may
        // quote the body, and this body holds a ticket.
        Ok(StatusCode::OK) => serde_json::from_slice(&answer.body)
            .map_err(|_| Error::Protocol(format!("the answer to POST {path} is not a ticket"))),
        Ok(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => Err(Error::Refused {
            status: answer.status,
        }),
        _ => Err(Error::Protocol(format!(
            "POST {path} was answered with HTTP {}",
            answer.status
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_content_range_is_read_whole_or_not_at_all() {
        assert_eq!(content_range("bytes 0-99/100"), Some((0..100, 100)));
        assert_eq!(content_range("bytes 10-19/*"), None);
        assert_eq!(content_range("bytes */100"), None);
        assert_eq!(content_range("items 0-9/100"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn http_and_socket_upgrades_time_out_when_the_peer_never_answers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let key = Credential::new("test");
        let session = async {
            tokio::join!(
                get(endpoint, "/", None),
                crate::Client::connect(endpoint, &key)
            )
        };
        let (http, ws) = tokio::time::timeout(std::time::Duration::from_secs(60), session)
            .await
            .unwrap();
        assert!(matches!(http, Err(Error::Transport(_))));
        assert!(matches!(ws, Err(Error::Transport(_))));
    }
}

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
use socket2::{SockRef, TcpKeepalive};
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

/// TCP keepalive timings applied to client sockets so half-open connections
/// surface promptly without adding platform-specific probe-count options.
const TCP_KEEPALIVE_TIME: Duration = Duration::from_secs(30);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

pub(crate) async fn within_deadline<T>(
    operation: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::time::timeout(IO_WAIT, operation)
        .await
        .map_err(|_| transport("timed out waiting for the server"))?
}

/// Applies TCP keepalive timings to a connected client socket so half-open
/// connections surface promptly without platform-specific probe-count options.
pub fn set_tcp_keepalive(stream: &TcpStream) {
    let keepalive = TcpKeepalive::new()
        .with_time(TCP_KEEPALIVE_TIME)
        .with_interval(TCP_KEEPALIVE_INTERVAL);
    let _ = SockRef::from(stream).set_tcp_keepalive(&keepalive);
}

pub(crate) async fn connect(endpoint: SocketAddr) -> Result<TcpStream, Error> {
    within_deadline(async {
        let stream = TcpStream::connect(endpoint).await.map_err(transport)?;
        set_tcp_keepalive(&stream);
        Ok(stream)
    })
    .await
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
    /// whole from its first byte, which [`Ranged::is_whole`] says. An
    /// RFC 9110 EOF-clamped `206 Partial Content` (`range.start..total` when
    /// `total < range.end`) is accepted.
    pub async fn get_range(
        &mut self,
        path: &str,
        credential: &Credential,
        range: std::ops::Range<u64>,
    ) -> Result<Ranged, Error> {
        let unexpected = |what: &str| Error::Protocol(format!("GET {path} {what}"));
        if range.is_empty() {
            return Err(unexpected(&format!(
                "asked for an empty range {}..{}",
                range.start, range.end
            )));
        }
        within_deadline(async {
            let last = range.end - 1;
            let request = self
                .request(Method::GET, path, Some(credential))?
                .header(RANGE, format!("bytes={}-{last}", range.start))
                .body(Full::new(Bytes::new()))
                .map_err(transport)?;
            let response = self.send(request).await?;
            let (whole, sent, total) = match response.status() {
                StatusCode::PARTIAL_CONTENT => {
                    let mut content_ranges = response.headers().get_all(CONTENT_RANGE).iter();
                    let raw = content_ranges
                        .next()
                        .filter(|_| content_ranges.next().is_none())
                        .and_then(|value| value.to_str().ok());
                    let (sent, total) = raw
                        .and_then(content_range)
                        .filter(|(sent, total)| {
                            sent.start == range.start && sent.end == range.end.min(*total)
                        })
                        .ok_or_else(|| unexpected("answered with another range"))?;
                    let expected_len = sent.end - sent.start;
                    if let Some(length) = content_length(response.headers(), &unexpected)?
                        && length != expected_len
                    {
                        return Err(unexpected(
                            "sent a Content-Length that disagrees with Content-Range",
                        ));
                    }
                    (false, sent, total)
                }
                StatusCode::OK => {
                    let total = content_length(response.headers(), &unexpected)?
                        .ok_or_else(|| unexpected("did not say its length"))?;
                    (true, 0..total, total)
                }
                StatusCode::RANGE_NOT_SATISFIABLE => {
                    let total = response
                        .headers()
                        .get(CONTENT_RANGE)
                        .and_then(|value| value.to_str().ok())
                        .and_then(unsatisfied_content_range);
                    let detail = match total {
                        Some(total) => {
                            format!("range not satisfiable (HTTP 416, total {total} bytes)")
                        }
                        None => "was answered with HTTP 416".to_owned(),
                    };
                    return Err(unexpected(&detail));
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
                range: sent,
                total,
                received: 0,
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
    range: std::ops::Range<u64>,
    total: u64,
    received: u64,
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

    /// The byte range this response carries (`0..total` when [`is_whole`](Self::is_whole),
    /// or the server's `Content-Range`, which may be clamped to `total` at EOF).
    pub fn range(&self) -> std::ops::Range<u64> {
        self.range.clone()
    }

    /// Its next bytes, or none once all have been read. It gives up when none
    /// has come for 30 seconds.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
        let expected = self.range.end - self.range.start;
        loop {
            let frame = tokio::time::timeout(DOWNLOAD_IDLE, self.body.frame())
                .await
                .map_err(|_| transport("the download stalled"))?;
            let Some(frame) = frame else {
                if self.received != expected {
                    return Err(transport(format!(
                        "range body ended after {} of {expected} bytes",
                        self.received
                    )));
                }
                return Ok(None);
            };
            if let Ok(data) = frame.map_err(transport)?.into_data() {
                if data.is_empty() {
                    continue;
                }
                self.received = self.received.saturating_add(data.len() as u64);
                if self.received > expected {
                    return Err(Error::Protocol(format!(
                        "range body exceeded expected {expected} bytes"
                    )));
                }
                return Ok(Some(data));
            }
        }
    }
}

fn content_length(
    headers: &hyper::HeaderMap,
    unexpected: &impl Fn(&str) -> Error,
) -> Result<Option<u64>, Error> {
    let Some(value) = headers.get(CONTENT_LENGTH) else {
        return Ok(None);
    };
    value
        .to_str()
        .ok()
        .and_then(parse_u64_digits)
        .map(Some)
        .ok_or_else(|| unexpected("sent an invalid Content-Length"))
}

fn parse_u64_digits(value: &str) -> Option<u64> {
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn strip_bytes_unit(value: &str) -> Option<&str> {
    let (unit, rest) = value.split_once(' ')?;
    unit.eq_ignore_ascii_case("bytes").then_some(rest)
}

/// What a `Content-Range` says: the bytes sent, and how long the whole is.
fn content_range(value: &str) -> Option<(std::ops::Range<u64>, u64)> {
    let rest = strip_bytes_unit(value)?;
    let (range, total) = rest.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let first = parse_u64_digits(first)?;
    let last = parse_u64_digits(last)?;
    let total = parse_u64_digits(total)?;
    let end = last.checked_add(1)?;
    (first <= last && end <= total).then_some((first..end, total))
}

/// Complete length reported by a `416` `Content-Range: bytes */<total>` header.
fn unsatisfied_content_range(value: &str) -> Option<u64> {
    parse_u64_digits(strip_bytes_unit(value)?.strip_prefix("*/")?)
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

    mod content_range_parsing {
        use super::*;

        #[test]
        fn rejects_inverted_or_out_of_bounds_ranges() {
            assert_eq!(content_range("bytes 20-10/100"), None);
            assert_eq!(content_range("bytes 0-100/100"), None);
            assert_eq!(content_range("bytes 0-0/0"), None);
            assert_eq!(content_range("bytes +0-9/10"), None);
            assert_eq!(content_range("bytes  0-9/10"), None);
            assert_eq!(content_range("bytes 0-9/10 "), None);
            assert_eq!(
                content_range(&format!("bytes 0-{}/{}", u64::MAX, u64::MAX)),
                None
            );
        }

        #[test]
        fn accepts_case_insensitive_bytes_unit() {
            assert_eq!(content_range("BYTES 0-0/1"), Some((0..1, 1)));
        }

        #[test]
        fn parses_unsatisfied_content_range() {
            assert_eq!(unsatisfied_content_range("bytes */42"), Some(42));
            assert_eq!(unsatisfied_content_range("bytes */*"), None);
        }
    }

    mod get_range_behavior {
        use std::net::Ipv4Addr;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use super::*;

        const ENDPOINT: SocketAddr =
            SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 4747);

        async fn serve_once(
            range: std::ops::Range<u64>,
            raw_response: &'static str,
        ) -> Result<(Ranged, Vec<u8>), Error> {
            let (ours, mut theirs) = tokio::io::duplex(4096);
            let credential = Credential::new("test");
            let server = async {
                let mut req = Vec::new();
                while !req.ends_with(b"\r\n\r\n") {
                    if let Ok(byte) = theirs.read_u8().await {
                        req.push(byte);
                    } else {
                        return;
                    }
                }
                theirs.write_all(raw_response.as_bytes()).await.unwrap();
                let _ = theirs.shutdown().await;
            };
            let client = async {
                let mut conn = Connection::over(ours, ENDPOINT).await?;
                let mut ranged = conn.get_range("/v1/audio", &credential, range).await?;
                let mut bytes = Vec::new();
                while let Some(chunk) = ranged.chunk().await? {
                    bytes.extend_from_slice(&chunk);
                }
                Ok((ranged, bytes))
            };
            let (result, ()) = tokio::join!(client, server);
            result
        }

        #[tokio::test(start_paused = true)]
        async fn accepts_eof_clamped_partial_content() {
            let (ranged, body) = serve_once(
                80..128,
                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 80-83/84\r\ncontent-length: 4\r\n\r\nlast",
            )
            .await
            .unwrap();
            assert!(!ranged.is_whole());
            assert_eq!(ranged.total(), 84);
            assert_eq!(body, b"last");
        }

        #[tokio::test(start_paused = true)]
        async fn rejects_truncated_mid_file_partial_content() {
            let err = serve_once(
                16..32,
                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 16-23/100\r\ncontent-length: 8\r\n\r\n12345678",
            )
            .await
            .unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        }

        #[tokio::test(start_paused = true)]
        async fn rejects_mismatched_content_length_on_partial_content() {
            let err = serve_once(
                0..4,
                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-3/10\r\ncontent-length: 2\r\n\r\nab",
            )
            .await
            .unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        }

        #[tokio::test(start_paused = true)]
        async fn rejects_duplicate_content_range_headers() {
            let err = serve_once(
                0..4,
                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-3/10\r\ncontent-range: bytes 0-3/10\r\ncontent-length: 4\r\n\r\nabcd",
            )
            .await
            .unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        }

        #[tokio::test(start_paused = true)]
        async fn reports_transport_error_when_chunked_partial_content_ends_early() {
            let err = serve_once(
                0..4,
                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-3/10\r\ntransfer-encoding: chunked\r\n\r\n2\r\nab\r\n0\r\n\r\n",
            )
            .await
            .unwrap_err();
            assert!(matches!(err, Error::Transport(_)), "{err:?}");
        }

        #[tokio::test(start_paused = true)]
        async fn rejects_chunked_partial_content_with_trailing_bytes() {
            let err = serve_once(
                0..4,
                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-3/10\r\ntransfer-encoding: chunked\r\n\r\n4\r\nabcd\r\n1\r\nx\r\n0\r\n\r\n",
            )
            .await
            .unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        }

        #[tokio::test(start_paused = true)]
        async fn rejects_empty_requested_range_before_sending() {
            let (ours, mut theirs) = tokio::io::duplex(1024);
            let credential = Credential::new("test");
            let mut conn = Connection::over(ours, ENDPOINT).await.unwrap();
            for empty in [0..0, 10..10, std::ops::Range { start: 10, end: 5 }] {
                let err = conn
                    .get_range("/v1/audio", &credential, empty)
                    .await
                    .unwrap_err();
                assert!(matches!(err, Error::Protocol(_)), "{err:?}");
            }
            drop(conn);
            let mut sent = Vec::new();
            theirs.read_to_end(&mut sent).await.unwrap();
            assert!(sent.is_empty(), "empty range must not send an HTTP request");
        }

        #[tokio::test(start_paused = true)]
        async fn reports_total_length_on_416() {
            let err = serve_once(
                100..128,
                "HTTP/1.1 416 Range Not Satisfiable\r\ncontent-range: bytes */84\r\ncontent-length: 0\r\n\r\n",
            )
            .await
            .unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("416") && msg.contains("84"), "{msg}");
        }

        #[tokio::test(start_paused = true)]
        async fn accepts_whole_200_with_zero_length() {
            let (ranged, body) = serve_once(0..16, "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            assert!(ranged.is_whole());
            assert_eq!(ranged.total(), 0);
            assert!(body.is_empty());
        }

        #[tokio::test(start_paused = true)]
        async fn rejects_200_without_content_length() {
            let err = serve_once(
                0..16,
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
            )
            .await
            .unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        }
    }

    mod tcp_connect {
        use super::*;

        #[tokio::test]
        async fn enables_keepalive() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = listener.local_addr().unwrap();
            let accept = tokio::spawn(async move { listener.accept().await });
            let stream = connect(endpoint).await.unwrap();
            assert!(SockRef::from(&stream).keepalive().unwrap());
            let _ = accept.await.unwrap().unwrap();
        }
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

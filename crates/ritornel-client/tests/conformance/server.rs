//! A server that does exactly what a test says, when it says it: it reads
//! each call the client makes, and answers it, sends events between, or ends
//! the connection, in whatever order the test writes down.
//!
//! The client talks to it through the same WebSocket code as to a real
//! server, over a pipe in memory. There is no port, thread or process, and
//! the tests run on tokio's paused time, so a script plays out the same way
//! every time and a wait that would never end fails at once.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use ritornel_client::contract::methods::Method;
use ritornel_client::contract::{Event, Frame, Id, Request, RequestId, Response, RpcError};
use ritornel_client::{Client, Credential, Stream};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::oneshot;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

/// Where the client is told the server is. Nothing is opened there.
pub(crate) const ENDPOINT: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 4747);

/// What the pipe holds of one side's bytes before that side waits.
const PIPE_BYTES: usize = 64 * 1024;

/// Far past every wait of the client's own. Time stands still but while every
/// task waits, so this is reached only by what would never come.
const NEVER: Duration = Duration::from_secs(600);

/// How long the client gives a connection that ends to say so, or to hand over
/// what had already come.
pub(crate) const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// A credential that opens nothing.
pub(crate) fn credential() -> Credential {
    Credential::new("invented")
}

/// The two ends of a connection that has sent nothing yet.
pub(crate) fn pipe() -> (DuplexStream, DuplexStream) {
    tokio::io::duplex(PIPE_BYTES)
}

/// What `future` comes to, or a failure if it never does.
pub(crate) async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(NEVER, future)
        .await
        .unwrap_or_else(|_| panic!("never {what}"))
}

/// A call the server has read and not answered.
#[derive(Debug)]
pub(crate) struct Asked {
    pub(crate) id: RequestId,
    pub(crate) params: Value,
}

/// The server's end of one connection. Dropping it cuts the connection off
/// with nothing said, as a crash or a lost network does.
pub(crate) struct Server {
    socket: WebSocketStream<DuplexStream>,
}

/// A client, and the server it is connected to.
pub(crate) async fn connect() -> (Client, Server) {
    connect_holding(PIPE_BYTES).await
}

/// As [`connect`], over a connection that holds `bytes` each way before the
/// side that writes them waits.
pub(crate) async fn connect_holding(bytes: usize) -> (Client, Server) {
    let (ours, theirs) = tokio::io::duplex(bytes);
    connect_over(ours, theirs).await
}

/// As [`connect_holding`], with what says that the client has let go of its
/// end, whether or not the server reads.
pub(crate) async fn connect_watched(bytes: usize) -> (Client, Server, oneshot::Receiver<()>) {
    let (ours, theirs) = tokio::io::duplex(bytes);
    let (held, let_go) = oneshot::channel();
    let ours = Watched {
        stream: ours,
        _held: held,
    };
    let (client, server) = connect_over(ours, theirs).await;
    (client, server, let_go)
}

async fn connect_over(ours: impl Stream, theirs: DuplexStream) -> (Client, Server) {
    let credential = credential();
    let (client, socket) = within("connected", async {
        tokio::join!(
            Client::connect_over(ours, ENDPOINT, &credential),
            tokio_tungstenite::accept_async(theirs),
        )
    })
    .await;
    let server = Server {
        socket: socket.unwrap(),
    };
    (client.unwrap(), server)
}

/// The client's end of a connection. Its channel closes as it is dropped.
struct Watched {
    stream: DuplexStream,
    _held: oneshot::Sender<()>,
}

impl AsyncRead for Watched {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Watched {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// As [`connect`], as a satellite's presence, which takes calls too.
pub(crate) async fn connect_peer() -> (Client, Server) {
    let (ours, theirs) = pipe();
    let credential = credential();
    let (client, socket) = within("connected", async {
        tokio::join!(
            Client::connect_peer_over(ours, ENDPOINT, &credential),
            tokio_tungstenite::accept_async(theirs),
        )
    })
    .await;
    let server = Server {
        socket: socket.unwrap(),
    };
    (client.unwrap(), server)
}

impl Server {
    /// The next frame the client sends. `None` once it has closed.
    async fn frame(&mut self) -> Option<Frame> {
        loop {
            match within("heard from", self.socket.next()).await? {
                Ok(Message::Text(text)) => return Some(Frame::decode(&text).unwrap()),
                Ok(Message::Ping(_) | Message::Pong(_)) => {}
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(other) => panic!("the client sends text: {other:?}"),
            }
        }
    }

    /// Reads the next call, which must be to `method`.
    pub(crate) async fn asked(&mut self, method: &str) -> Asked {
        let Some(Frame::Request(request)) = self.frame().await else {
            panic!("the client made no call to {method}");
        };
        assert_eq!(request.method, method);
        Asked {
            id: request.id,
            params: request.params.unwrap(),
        }
    }

    /// Reads the next call, which must be to `M`, with the params the
    /// contract gives it.
    pub(crate) async fn asked_for<M: Method>(&mut self) -> (Asked, M::Params) {
        let asked = self.asked(M::NAME).await;
        let params = serde_json::from_value(asked.params.clone()).unwrap();
        (asked, params)
    }

    /// Reads the client's answer to a call this server made.
    pub(crate) async fn answered(&mut self) -> Response {
        match self.frame().await {
            Some(Frame::Response(response)) => response,
            other => panic!("the client answered nothing: {other:?}"),
        }
    }

    /// Answers `asked` with `result`.
    pub(crate) async fn answer(&mut self, asked: &Asked, result: impl Serialize) {
        self.reply(asked, Ok(serde_json::to_value(result).unwrap()))
            .await;
    }

    /// Answers `asked` with an error.
    pub(crate) async fn refuse(&mut self, asked: &Asked, error: RpcError) {
        self.reply(asked, Err(error)).await;
    }

    async fn reply(&mut self, asked: &Asked, outcome: Result<Value, RpcError>) {
        let id = Some(asked.id.clone());
        self.say(&Frame::Response(Response { id, outcome }).encode())
            .await;
    }

    /// Sends an event.
    pub(crate) async fn event(&mut self, event: &Event) {
        let params = serde_json::to_value(event).unwrap();
        self.notify("event", params).await;
    }

    /// Sends a notification, whether or not the contract has it.
    pub(crate) async fn notify(&mut self, method: &str, params: Value) {
        self.say(&json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string())
            .await;
    }

    /// Calls the client, as a hub calls a satellite's player.
    pub(crate) async fn call(&mut self, id: i64, method: &str) {
        let request = Request {
            id: RequestId::Number(id),
            method: method.to_owned(),
            params: None,
        };
        self.say(&Frame::Request(request).encode()).await;
    }

    /// Sends `text` as one message, whatever it is.
    pub(crate) async fn say(&mut self, text: &str) {
        self.send(Message::text(text)).await;
    }

    /// Sends a message.
    pub(crate) async fn send(&mut self, message: Message) {
        within("took a message", self.socket.send(message))
            .await
            .unwrap();
    }

    /// Sends the head of a message and some of the text it promises, and no
    /// more.
    pub(crate) async fn begin_a_message(&mut self) {
        // A whole text frame of 100 bytes, of which twelve come.
        let mut sent = vec![0x81, 100];
        sent.extend_from_slice(br#"{"jsonrpc":""#);
        let stream = self.socket.get_mut();
        stream.write_all(&sent).await.unwrap();
        stream.flush().await.unwrap();
    }

    /// Waits for `duration` while answering client WebSocket Pings, like a live
    /// server handling a slow RPC.
    pub(crate) async fn wait_while_answering_pings(&mut self, duration: Duration) {
        // sleep: simulated slow server call on paused time while answering pings.
        let sleep = tokio::time::sleep(duration);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                () = &mut sleep => return,
                msg = self.socket.next() => match msg {
                    Some(Ok(Message::Ping(payload))) => {
                        self.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    other => panic!("unexpected frame while waiting: {other:?}"),
                },
            }
        }
    }

    /// Closes the connection as a server that stops does.
    pub(crate) async fn close(mut self) {
        let _ = self.socket.close(None).await;
    }

    /// Waits until the client has gone.
    pub(crate) async fn gone(&mut self) {
        while self.frame().await.is_some() {}
    }
}

/// The next event, which must come.
pub(crate) async fn next_event(client: &mut Client) -> Event {
    within("sent an event", client.next_event())
        .await
        .expect("the connection has closed")
        .expect("unexpected event stream error")
}

/// An invented ID.
pub(crate) fn id(byte: u8) -> Id {
    Id::from_bytes([byte; 16])
}

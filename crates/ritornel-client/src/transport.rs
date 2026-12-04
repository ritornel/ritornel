//! What carries frames between the client and a server: a socket, or a
//! pair of channels in memory. Both carry a frame as text, so the encoding
//! is the same and only the transport differs ("Transport-neutral
//! dispatcher" in docs/internals/contract.md).

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use ritornel_contract::route;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::{self, Message};

use crate::error::transport;
use crate::http::Stream;
use crate::{Credential, Error, http};

/// The socket, over whatever connection it was opened on.
type Socket = WebSocketStream<Box<dyn Stream>>;

pub(crate) enum Transport {
    Socket(Box<Socket>),
    Memory {
        outgoing: Sender<String>,
        incoming: Receiver<String>,
    },
}

impl Transport {
    /// Opens the socket at `endpoint`, presenting the credential in an
    /// `Authorization` header on the upgrade.
    pub(crate) async fn connect(
        endpoint: SocketAddr,
        credential: &Credential,
    ) -> Result<Self, Error> {
        let stream = http::connect(endpoint).await?;
        Self::upgrade(stream, endpoint, credential).await
    }

    /// Opens the socket over a connection that is already made to
    /// `endpoint`. The credential is first sent here, so a caller that has
    /// something to check about who is at the other end checks it between
    /// connecting and this.
    pub(crate) async fn upgrade(
        stream: impl Stream,
        endpoint: SocketAddr,
        credential: &Credential,
    ) -> Result<Self, Error> {
        let mut request = format!("ws://{endpoint}{}", route::WS)
            .into_client_request()
            .map_err(transport)?;
        request
            .headers_mut()
            .insert(AUTHORIZATION, http::authorization(credential)?);
        http::within_deadline(async {
            let stream: Box<dyn Stream> = Box::new(stream);
            match tokio_tungstenite::client_async(request, stream).await {
                Ok((socket, _)) => Ok(Self::Socket(Box::new(socket))),
                Err(tungstenite::Error::Http(response)) => Err(Error::Refused {
                    status: response.status().as_u16(),
                }),
                Err(other) => Err(transport(other)),
            }
        })
        .await
    }

    pub(crate) fn supports_ping(&self) -> bool {
        matches!(self, Self::Socket(_))
    }

    pub(crate) fn split(self) -> (Writer, Reader) {
        match self {
            Self::Socket(socket) => {
                let (writer, reader) = (*socket).split();
                (Writer::Socket(writer), Reader::Socket(reader))
            }
            Self::Memory { outgoing, incoming } => {
                (Writer::Memory(outgoing), Reader::Memory(incoming))
            }
        }
    }
}

/// The reason every pending call loses its reply when the connection ends.
#[derive(Clone)]
pub(crate) enum Lost {
    Transport(String),
    Protocol(String),
}

impl From<Lost> for Error {
    fn from(lost: Lost) -> Self {
        match lost {
            Lost::Transport(message) => Self::Transport(message),
            Lost::Protocol(message) => Self::Protocol(message),
        }
    }
}

pub(crate) enum Writer {
    Socket(SplitSink<Socket, Message>),
    Memory(Sender<String>),
}

pub(crate) enum Reader {
    Socket(SplitStream<Socket>),
    Memory(Receiver<String>),
}

/// One message read from the underlying transport.
pub(crate) enum Incoming {
    /// A JSON-RPC text frame.
    Text(String),
    /// A WebSocket Ping or Pong proving the peer is alive.
    Alive,
}

/// Maximum time a single WebSocket write or ping may remain blocked before
/// treating the socket as stalled.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

impl Writer {
    /// Sends one frame.
    pub(crate) async fn send(&mut self, text: String) -> Result<(), Lost> {
        match self {
            Self::Socket(socket) => {
                tokio::time::timeout(WRITE_TIMEOUT, socket.send(Message::Text(text.into())))
                    .await
                    .map_err(|_| Lost::Transport("timed out writing to the server".into()))?
                    .map_err(|error| Lost::Transport(error.to_string()))
            }
            Self::Memory(outgoing) => outgoing
                .send(text)
                .await
                .map_err(|_| Lost::Transport("the connection closed".into())),
        }
    }

    /// Sends a WebSocket Ping.
    pub(crate) async fn ping(&mut self) -> Result<(), Lost> {
        match self {
            Self::Socket(socket) => tokio::time::timeout(
                WRITE_TIMEOUT,
                socket.send(Message::Ping(Default::default())),
            )
            .await
            .map_err(|_| Lost::Transport("timed out writing to the server".into()))?
            .map_err(|error| Lost::Transport(error.to_string())),
            Self::Memory(_) => Ok(()),
        }
    }

    pub(crate) async fn close(&mut self) {
        if let Self::Socket(socket) = self {
            let _ = socket.close().await;
        }
    }
}

impl Reader {
    /// The next message. `None` when the other side has closed cleanly.
    pub(crate) async fn receive(&mut self) -> Option<Result<Incoming, Lost>> {
        match self {
            Self::Socket(socket) => loop {
                return match socket.next().await? {
                    Ok(Message::Text(text)) => Some(Ok(Incoming::Text(text.as_str().to_owned()))),
                    Ok(Message::Ping(_) | Message::Pong(_)) => Some(Ok(Incoming::Alive)),
                    Ok(Message::Frame(_)) => continue,
                    Ok(Message::Close(_)) => None,
                    Ok(Message::Binary(_)) => Some(Err(Lost::Protocol(
                        "a frame is text, and the server sent bytes".to_owned(),
                    ))),
                    Err(error) => Some(Err(Lost::Transport(error.to_string()))),
                };
            },
            Self::Memory(incoming) => incoming.recv().await.map(|text| Ok(Incoming::Text(text))),
        }
    }
}

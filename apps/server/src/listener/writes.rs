//! Socket write deadlines. A renderer may leave its track paused until its grant ends.

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, MaybeDone, maybe_done};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;
use tokio_io_timeout::TimeoutWriter;

pub(super) const WRITE_IDLE: Duration = Duration::from_secs(60);

/// Only a successful audio GET from the renderer carries this response extension.
#[derive(Clone)]
pub(crate) struct RendererAudio(pub(super) watch::Receiver<()>);

type GrantEnded = MaybeDone<BoxFuture<'static, ()>>;

#[derive(Clone, Default)]
pub(super) struct WritePolicy {
    ended: Arc<Mutex<Option<GrantEnded>>>,
}

impl WritePolicy {
    pub(super) fn for_response(&self, renderer: Option<RendererAudio>) {
        let mut ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        *ended = renderer.map(|RendererAudio(mut grant)| {
            maybe_done(
                async move {
                    let _ = grant.changed().await;
                }
                .boxed(),
            )
        });
    }

    pub(super) fn stream<S: AsyncRead + AsyncWrite + Unpin>(
        self,
        stream: S,
    ) -> impl AsyncRead + AsyncWrite + Unpin {
        ResponseIo {
            io: Box::pin(TimeoutWriter::new(stream)),
            policy: self,
        }
    }
}

struct ResponseIo<S> {
    io: Pin<Box<TimeoutWriter<S>>>,
    policy: WritePolicy,
}

impl<S: AsyncWrite> ResponseIo<S> {
    fn write<T>(
        &mut self,
        cx: &mut Context<'_>,
        op: impl FnOnce(Pin<&mut TimeoutWriter<S>>, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let mut ended = self
            .policy
            .ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let timeout = ended.is_none().then_some(WRITE_IDLE);
        if self.io.timeout() != timeout {
            self.io.as_mut().set_timeout_pinned(timeout);
        }

        let result = op(self.io.as_mut(), cx);
        // Hyper also flushes idle keep-alive connections after a track finishes.
        // A revoked grant cuts off only a write that is still blocked.
        if result.is_pending()
            && let Some(grant) = ended.as_mut()
            && Pin::new(grant).poll(cx).is_ready()
        {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "renderer stream ended",
            )));
        }
        result
    }
}

impl<S: AsyncRead> AsyncRead for ResponseIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.io.as_mut().poll_read(cx, buf)
    }
}

impl<S: AsyncWrite> AsyncWrite for ResponseIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.write(cx, |io, cx| io.poll_write(cx, buf))
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.write(cx, |io, cx| io.poll_write_vectored(cx, bufs))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.write(cx, AsyncWrite::poll_flush)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.write(cx, AsyncWrite::poll_shutdown)
    }
}

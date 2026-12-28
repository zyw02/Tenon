//! Carry a native Bridge link over an application's authenticated, ordered
//! message channel. A message is a fragment of the byte stream. It need not
//! match a Bridge frame. This module performs no authentication or retry.
use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
pub use tokio_util::bytes::Bytes;

/// Limit allocation in the underlying receiver to this size before decoding.
pub const MAX_MESSAGE: usize = 16 * 1024;

/// A single full-duplex connection. Each direction must make progress
/// independently. On Pending, register the waker without consuming the
/// input. Use bounded queues and release the transport on Drop, including
/// cancellation during the handshake or a failed graceful close.
pub trait MessageChannel: Unpin {
    /// One nonempty packet of at most MAX_MESSAGE bytes, or None at EOF
    /// after any transport-level closing replies have been flushed.
    fn poll_receive(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Bytes>>>;
    /// Accept a whole packet once. Pending applies backpressure to the writer.
    fn poll_send(&mut self, cx: &mut Context<'_>, packet: &[u8]) -> Poll<io::Result<()>>;
    /// Finish writing any accepted packets, including transport-level replies.
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
    /// Finish sending buffered data and close the write side.
    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}

/// An AsyncRead + AsyncWrite adapter with no background tasks. Only the
/// unread portion of one incoming packet is retained. Pass it to
/// Node::attach_authenticated or return it from Node::dial_authenticated.
pub struct MessageStream<C> {
    channel: C,
    input: Bytes,
    eof: bool,
    closing: bool,
    closed: bool,
}

impl<C: MessageChannel> MessageStream<C> {
    pub fn new(channel: C) -> Self {
        Self {
            channel,
            input: Bytes::new(),
            eof: false,
            closing: false,
            closed: false,
        }
    }
}

impl<C: MessageChannel> AsyncRead for MessageStream<C> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.input.is_empty() && !self.eof {
            match ready!(self.channel.poll_receive(cx))? {
                None => self.eof = true,
                Some(bytes) if (1..=MAX_MESSAGE).contains(&bytes.len()) => self.input = bytes,
                Some(_) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid Bridge message length",
                    )));
                }
            }
        }
        if self.eof {
            return Poll::Ready(Ok(()));
        }
        let n = buf.remaining().min(self.input.len());
        buf.put_slice(&self.input.split_to(n));
        Poll::Ready(Ok(()))
    }
}

impl<C: MessageChannel> AsyncWrite for MessageStream<C> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if self.eof || self.closing {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let n = buf.len().min(MAX_MESSAGE);
        ready!(self.channel.poll_send(cx, &buf[..n]))?;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.closed {
            return Poll::Ready(Ok(()));
        }
        self.channel.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.closed {
            return Poll::Ready(Ok(()));
        }
        self.closing = true;
        let result = ready!(self.channel.poll_close(cx));
        self.closed = true;
        Poll::Ready(result)
    }
}

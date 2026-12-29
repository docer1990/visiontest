use std::cell::Cell;
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

// One HTTP/1 request per socket, with a fixed-length body. Count only bytes
// accepted by the socket after the header terminator, even across short writes.
pub(super) struct Transport<'a> {
    socket: TcpStream,
    sent: Option<&'a Cell<Option<u64>>>,
    tail: u32,
}

impl<'a> Transport<'a> {
    pub fn new(socket: TcpStream, sent: Option<&'a Cell<Option<u64>>>) -> Self {
        Self {
            socket,
            sent,
            tail: 0,
        }
    }

    fn written(&mut self, data: &[u8]) {
        let Some(sent) = self.sent else { return };
        if let Some(total) = sent.get() {
            sent.set(Some(total + data.len() as u64));
            return;
        }
        for (index, &byte) in data.iter().enumerate() {
            self.tail = (self.tail << 8) | u32::from(byte);
            if self.tail == u32::from_be_bytes(*b"\r\n\r\n") {
                sent.set(Some((data.len() - index - 1) as u64));
                break;
            }
        }
    }
}

impl AsyncRead for Transport<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl AsyncWrite for Transport<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = ready!(Pin::new(&mut self.socket).poll_write(cx, buf))?;
        self.written(&buf[..n]);
        Poll::Ready(Ok(n))
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let n = ready!(Pin::new(&mut self.socket).poll_write_vectored(cx, bufs))?;
        if self.sent.is_some() {
            let mut left = n;
            for buf in bufs {
                let len = left.min(buf.len());
                self.written(&buf[..len]);
                left -= len;
                if left == 0 {
                    break;
                }
            }
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

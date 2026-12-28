//! Gate each frame header before Tungstenite allocates its payload. Never
//! read ahead into the next frame, which needs a separate reservation.
use super::CLIENT_LIMIT;
use crate::transport::Budget;
use std::{
    io::{self, Cursor},
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::OwnedSemaphorePermit,
};
use tokio_tungstenite::tungstenite::protocol::frame::{FrameHeader, coding::OpCode};

pub(super) struct Ingress<S> {
    inner: S,
    budget: Budget,
    header: [u8; 14],
    filled: usize,
    remaining: usize,
    message: usize,
    held: Option<OwnedSemaphorePermit>,
    pub(super) rejected: bool,
}
impl<S> Ingress<S> {
    pub(super) fn new(inner: S, budget: Budget) -> Self {
        Self {
            inner,
            budget,
            header: [0; 14],
            filled: 0,
            remaining: 0,
            message: 0,
            held: None,
            rejected: false,
        }
    }
    pub(super) fn take_message(&mut self) -> Option<OwnedSemaphorePermit> {
        self.message = 0;
        self.held.take()
    }
    fn accept_header(&mut self) -> io::Result<()> {
        let Some((header, len)) = FrameHeader::parse(&mut Cursor::new(&self.header[..self.filled]))
            .map_err(|_| io::ErrorKind::InvalidData)?
        else {
            return Ok(());
        };
        let size = usize::try_from(len).map_err(|_| io::ErrorKind::InvalidData)?;
        match header.opcode {
            OpCode::Control(_) if size > 125 => return Err(io::ErrorKind::InvalidData.into()),
            OpCode::Control(_) => {}
            OpCode::Data(_) => {
                if size > CLIENT_LIMIT - self.message
                    || !self.budget.grow(&mut self.held, self.message + size)
                {
                    self.rejected = true;
                    return Err(io::Error::other("WebSocket input limit"));
                }
                self.message += size;
            }
        }
        self.filled = 0;
        self.remaining = size;
        Ok(())
    }
}
impl<S: AsyncRead + Unpin> AsyncRead for Ingress<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let header = this.remaining == 0;
        let limit = if !header {
            this.remaining
        } else if this.filled < 2 {
            2 - this.filled
        } else {
            // RFC 6455: base header, extended length, optional masking key.
            let extra = match this.header[1] & 127 {
                126 => 2,
                127 => 8,
                _ => 0,
            };
            2 + extra + if this.header[1] & 128 != 0 { 4 } else { 0 } - this.filled
        };
        let mut part = ReadBuf::new(out.initialize_unfilled_to(limit.min(out.remaining())));
        ready!(Pin::new(&mut this.inner).poll_read(cx, &mut part))?;
        let n = part.filled().len();
        if header && n > 0 {
            this.header[this.filled..this.filled + n].copy_from_slice(part.filled());
            this.filled += n;
            this.accept_header()?;
        } else {
            this.remaining -= n;
        }
        out.advance(n);
        Poll::Ready(Ok(()))
    }
}
impl<S: AsyncWrite + Unpin> AsyncWrite for Ingress<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn concurrent_headers_share_512_mib_before_payload_arrives() {
        const M: usize = 1024 * 1024;
        let budget = Budget::new(512 * M);
        let mut readers = vec![];
        for size in [96, 96, 96, 96, 96, 32, 1] {
            let mut header = vec![0x81, 0xff];
            header.extend_from_slice(&((size * M) as u64).to_be_bytes());
            header.extend_from_slice(&[0; 4]);
            let mut reader = Ingress::new(Cursor::new(header), budget.clone());
            let result = reader.read_exact(&mut [0; 14]).await;
            if size == 1 {
                assert!(result.is_err() && reader.rejected);
                break;
            }
            result.unwrap();
            readers.push(reader);
        }
        assert!(!budget.grow(&mut None, 1));
        readers.pop();
        assert!(budget.grow(&mut None, 32 * M));
        assert!(!budget.grow(&mut None, 32 * M + 1));
        drop(readers);
        assert!(budget.grow(&mut None, 512 * M));
    }
    #[tokio::test]
    async fn fragmented_input_and_ping_keep_one_reservation() {
        let budget = Budget::new(65536);
        let mut wire = vec![
            0x01, 0x81, 0, 0, 0, 0, b'a', 0x89, 0x80, 0, 0, 0, 0, 0x80, 0xfe, 0, 126, 0, 0, 0, 0,
        ];
        wire.extend_from_slice(&[b'b'; 126]);
        let mut reader = Ingress::new(wire.as_slice(), budget.clone());
        for byte in &wire {
            assert_eq!(reader.read_u8().await.unwrap(), *byte)
        }
        assert_eq!(reader.message, 127);
        let guard = reader.take_message();
        assert!(!budget.grow(&mut None, 1));
        drop(guard);
        assert!(budget.grow(&mut None, 65536));
    }
}

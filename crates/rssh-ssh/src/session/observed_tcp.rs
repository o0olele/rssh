use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rssh_config::diagnostics::{IoErrorKind, TcpSnapshot};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

const ERROR_KINDS: &[io::ErrorKind] = {
    use io::ErrorKind::*;
    &[
        NotFound,
        PermissionDenied,
        ConnectionRefused,
        ConnectionReset,
        HostUnreachable,
        NetworkUnreachable,
        ConnectionAborted,
        NotConnected,
        AddrInUse,
        AddrNotAvailable,
        NetworkDown,
        BrokenPipe,
        AlreadyExists,
        WouldBlock,
        NotADirectory,
        IsADirectory,
        DirectoryNotEmpty,
        ReadOnlyFilesystem,
        StaleNetworkFileHandle,
        InvalidInput,
        InvalidData,
        TimedOut,
        WriteZero,
        StorageFull,
        NotSeekable,
        QuotaExceeded,
        FileTooLarge,
        ResourceBusy,
        ExecutableFileBusy,
        Deadlock,
        CrossesDevices,
        TooManyLinks,
        InvalidFilename,
        ArgumentListTooLong,
        Interrupted,
        Unsupported,
        UnexpectedEof,
        OutOfMemory,
        Other,
    ]
};

#[derive(Debug, Default)]
struct Direction {
    bytes: AtomicU64,
    operations: AtomicU64,
    last_success_ms: AtomicU64,
    last_error: AtomicU8,
}

impl Direction {
    fn record_success(&self, bytes: usize, at_ms: u64) {
        self.bytes.fetch_add(bytes as u64, Relaxed);
        self.operations.fetch_add(1, Relaxed);
        self.last_success_ms.store(at_ms.saturating_add(1), Relaxed);
    }

    fn record_error(&self, error: &io::Error) {
        let code = ERROR_KINDS
            .iter()
            .position(|&kind| kind == error.kind())
            .unwrap_or(ERROR_KINDS.len() - 1);
        self.last_error.store(code as u8 + 1, Relaxed);
    }

    fn error(&self) -> Option<IoErrorKind> {
        let index = self.last_error.load(Relaxed).checked_sub(1)?;
        Some(IoErrorKind(ERROR_KINDS[usize::from(index)]))
    }
}

#[derive(Debug)]
pub(super) struct TcpObservation {
    connected_at: Instant,
    connected_at_utc_ms: u64,
    rx: Direction,
    tx: Direction,
    first_eof_ms: AtomicU64,
}

impl TcpObservation {
    pub(super) fn new() -> Self {
        Self {
            connected_at: Instant::now(),
            connected_at_utc_ms: millis(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default(),
            ),
            rx: Direction::default(),
            tx: Direction::default(),
            first_eof_ms: AtomicU64::new(0),
        }
    }

    pub(super) fn elapsed_ms(&self) -> u64 {
        millis(self.connected_at.elapsed())
    }

    pub(super) fn snapshot(&self) -> TcpSnapshot {
        TcpSnapshot {
            connected_at_utc_ms: self.connected_at_utc_ms,
            rx_bytes: self.rx.bytes.load(Relaxed),
            tx_bytes: self.tx.bytes.load(Relaxed),
            rx_operations: self.rx.operations.load(Relaxed),
            tx_operations: self.tx.operations.load(Relaxed),
            last_rx_ms: self.rx.last_success_ms.load(Relaxed).checked_sub(1),
            last_tx_ms: self.tx.last_success_ms.load(Relaxed).checked_sub(1),
            first_eof_ms: self.first_eof_ms.load(Relaxed).checked_sub(1),
            last_rx_error: self.rx.error(),
            last_tx_error: self.tx.error(),
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(super) struct ObservedTcpStream {
    stream: TcpStream,
    observation: Arc<TcpObservation>,
}

impl ObservedTcpStream {
    pub(super) fn new(stream: TcpStream, observation: Arc<TcpObservation>) -> Self {
        Self {
            stream,
            observation,
        }
    }

    fn observe_write(&self, result: &Poll<io::Result<usize>>) {
        match result {
            Poll::Ready(Ok(written)) if *written != 0 => {
                self.observation
                    .tx
                    .record_success(*written, self.observation.elapsed_ms());
            }
            Poll::Ready(Err(error)) => self.observation.tx.record_error(error),
            _ => {}
        }
    }
}

impl AsyncRead for ObservedTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let filled = buffer.filled().len();
        let can_read = buffer.remaining() > 0;
        let result = Pin::new(&mut self.stream).poll_read(cx, buffer);
        match &result {
            Poll::Ready(Ok(())) if can_read => {
                let received = buffer.filled().len() - filled;
                let at_ms = self.observation.elapsed_ms();
                if received > 0 {
                    self.observation.rx.record_success(received, at_ms);
                } else {
                    let _ = self.observation.first_eof_ms.compare_exchange(
                        0,
                        at_ms.saturating_add(1),
                        Relaxed,
                        Relaxed,
                    );
                }
            }
            Poll::Ready(Err(error)) => self.observation.rx.record_error(error),
            _ => {}
        }
        result
    }
}

impl AsyncWrite for ObservedTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buffer);
        self.observe_write(&result);
        result
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, buffers);
        self.observe_write(&result);
        result
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        if let Poll::Ready(Err(error)) = &result {
            self.observation.tx.record_error(error);
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_shutdown(cx);
        if let Poll::Ready(Err(error)) = &result {
            self.observation.tx.record_error(error);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn aggregates_reads_writes_and_retains_first_fin() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        let observation = Arc::new(TcpObservation::new());
        let mut client = ObservedTcpStream::new(client, observation.clone());

        peer.write_all(b"read").await.unwrap();
        assert_eq!(client.read(&mut []).await.unwrap(), 0);
        assert!(observation.snapshot().first_eof_ms.is_none());
        let mut inbound = [0; 4];
        client.read_exact(&mut inbound).await.unwrap();
        assert_eq!(&inbound, b"read");

        client.write_all(b"write").await.unwrap();
        let mut outbound = [0; 5];
        peer.read_exact(&mut outbound).await.unwrap();
        assert_eq!(&outbound, b"write");

        peer.shutdown().await.unwrap();
        assert_eq!(client.read(&mut inbound).await.unwrap(), 0);
        let first_fin = observation.snapshot();
        assert_eq!(client.read(&mut inbound).await.unwrap(), 0);
        assert_eq!(observation.snapshot(), first_fin);
        assert_eq!(first_fin.rx_bytes, 4);
        assert_eq!(first_fin.tx_bytes, 5);
        assert!(first_fin.rx_operations > 0);
        assert!(first_fin.tx_operations > 0);
        assert!(first_fin.first_eof_ms >= first_fin.last_rx_ms);
    }
}

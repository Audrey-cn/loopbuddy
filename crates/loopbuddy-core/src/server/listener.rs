//! A stalled client can block Hyper's socket flush before it polls the response body.
//! Wake the connection itself when the listener's graceful drain deadline expires.
use axum::serve::Listener;
use std::{
    io::{self, IoSlice},
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

pub(super) fn cancellable(
    listener: TcpListener,
    stop: CancellationToken,
) -> impl Listener<Addr = SocketAddr> {
    CancellableListener { listener, stop }
}

struct CancellableListener {
    listener: TcpListener,
    stop: CancellationToken,
}

impl Listener for CancellableListener {
    type Io = Connection;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // Keep Axum's retry policy for transient accept errors.
        let (stream, addr) = Listener::accept(&mut self.listener).await;
        let cancelled = Some(Box::pin(self.stop.clone().cancelled_owned()));
        (Connection { stream, cancelled }, addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

struct Connection {
    stream: TcpStream,
    cancelled: Option<Pin<Box<WaitForCancellationFutureOwned>>>,
}

impl Connection {
    fn active(&mut self, cx: &mut Context<'_>) -> io::Result<Pin<&mut TcpStream>> {
        if let Some(wait) = &mut self.cancelled
            && wait.as_mut().poll(cx).is_pending()
        {
            return Ok(Pin::new(&mut self.stream));
        }
        self.cancelled = None;
        Err(io::ErrorKind::ConnectionAborted.into())
    }
}

impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.active(cx)?.poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.active(cx)?.poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.active(cx)?.poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.active(cx)?.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.active(cx)?.poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::ConfigStore,
        server::{BridgeMetrics, ChatReceipt, observe},
        usage::UsageWriter,
    };
    use axum::{Router, body::Body, routing::get};
    use bytes::Bytes;
    use futures_util::stream;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::AsyncWriteExt,
        sync::oneshot,
        time::{Duration, sleep, timeout},
    };

    #[tokio::test]
    async fn forced_stop_releases_stalled_download_and_flushes_cancelled_usage() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(dir.path());
        let (writer, flushed) = UsageWriter::start(store.clone());
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let chunks = Arc::new(AtomicUsize::new(0));
        let handler = {
            let (chunks, stop) = (chunks.clone(), stop.clone());
            move || async move {
                let receipt = ChatReceipt::start(Arc::new(BridgeMetrics::default()), writer);
                let bytes = Bytes::from(format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}],\"usage\":{{\"total_tokens\":17}}}}\n\n",
                    "x".repeat(64 * 1024)
                ));
                let frames = stream::repeat_with(move || {
                    chunks.fetch_add(1, Ordering::Relaxed);
                    Ok(bytes.clone())
                });
                Body::from_stream(observe(frames, receipt, stop))
            }
        };
        let router = Router::new().route("/", get(handler));
        let listener = cancellable(listener, stop.clone());
        let (shutdown, stopping) = oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopping.await;
                })
                .await
                .unwrap();
        });

        // Send a request but deliberately never read the response. Wait for TCP
        // backpressure instead of assuming a particular OS socket buffer size.
        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        timeout(Duration::from_secs(4), async {
            loop {
                let n = chunks.load(Ordering::Relaxed);
                sleep(Duration::from_millis(100)).await;
                if n > 0 && n == chunks.load(Ordering::Relaxed) {
                    break;
                }
            }
        })
        .await
        .expect("downstream did not stall");
        shutdown.send(()).unwrap();
        tokio::task::yield_now().await;
        stop.cancel();
        timeout(Duration::from_secs(2), task)
            .await
            .expect("connection survived forced stop")
            .unwrap();
        timeout(Duration::from_secs(2), flushed)
            .await
            .unwrap()
            .unwrap();
        let day = store.usage().unwrap();
        assert_eq!((day.requests, day.cancelled, day.known_tokens), (1, 1, 17));
        drop(client);
    }
}

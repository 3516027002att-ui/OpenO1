//! Leave ownership of connection tasks with Axum. Dropping the serve future
//! would let detached handlers race runtime and storage teardown.
use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use axum::body::{Body, HttpBody};
use axum::extract::Request;
use axum::serve::Listener;
use futures::StreamExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// Report an error for an incomplete upload. A plain end-of-stream would
/// cause the artifact handler to publish the partial file as a valid blob.
pub(crate) fn guard_upload(
    request: Request,
    shutdown: Option<CancellationToken>,
) -> (Request, Option<Arc<AtomicBool>>) {
    let Some(shutdown) = shutdown.filter(|_| !request.body().is_end_stream()) else {
        return (request, None);
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let interrupted = Arc::clone(&cancelled);
    let request = request.map(|body| {
        let mut chunks = body.into_data_stream();
        let mut stop = Box::pin(shutdown.cancelled_owned());
        Body::from_stream(futures::stream::poll_fn(move |cx| {
            // Prefer buffered data and real EOF, even if shutdown just began.
            let next = chunks.poll_next_unpin(cx);
            if next.is_pending() && stop.as_mut().poll(cx).is_ready() {
                // Hyper may already have delivered every Content-Length byte
                // while its channel is still waiting for the sender to drop.
                if chunks.is_end_stream() {
                    return Poll::Ready(None);
                }
                interrupted.store(true, Ordering::Release);
                return Poll::Ready(Some(Err(axum::Error::new(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "shutdown interrupted an incomplete request body",
                )))));
            }
            next
        }))
    });
    (request, Some(cancelled))
}

pub(crate) struct DrainListener {
    inner: TcpListener,
    shutdown: CancellationToken,
}

impl DrainListener {
    pub(crate) fn new(inner: TcpListener, shutdown: CancellationToken) -> Self {
        Self { inner, shutdown }
    }
}

impl Listener for DrainListener {
    type Io = DrainStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, address) = Listener::accept(&mut self.inner).await;
        (DrainStream::new(stream, self.shutdown.clone()), address)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

pub(crate) struct DrainStream<T> {
    inner: T,
    stop: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl<T> DrainStream<T> {
    fn new(inner: T, shutdown: CancellationToken) -> Self {
        Self {
            inner,
            stop: Box::pin(shutdown.cancelled_owned()),
        }
    }

    fn check_write<R>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<R>>,
    ) -> Poll<io::Result<R>> {
        if result.is_pending() && self.stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()));
        }
        result
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for DrainStream<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // Hyper probes for EOF while an active handler is awaiting storage.
        // Cancelling socket reads here could discard an in-flight write.
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for DrainStream<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.check_write(cx, result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.check_write(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        self.check_write(cx, result)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use axum::body::{Bytes, to_bytes};
    use axum::http::StatusCode;
    use futures::stream;
    use openo1_runtime::OpenO1Runtime;
    use openo1_storage::sha256_hex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;
    use tokio::time::{Duration, timeout};
    use tower::ServiceExt;

    use super::*;
    use crate::{DaemonState, SecurityConfig, build_router};

    const LIMIT: Duration = Duration::from_secs(5);

    fn post(path: &str, body: Body) -> Request {
        axum::http::Request::post(path)
            .header("Host", "127.0.0.1:3000")
            .header("Authorization", "Bearer test")
            .header("Idempotency-Key", "upload-key")
            .header(
                "Content-Type",
                if path == "/v1/artifacts" {
                    "application/octet-stream"
                } else {
                    "application/json"
                },
            )
            .body(body)
            .unwrap()
    }

    fn partial_body() -> (Body, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let chunks = stream::once(async { Ok::<_, io::Error>(Bytes::from_static(b"{}")) }).chain(
            stream::once(async move {
                tx.send(()).unwrap();
                std::future::pending::<io::Result<Bytes>>().await
            }),
        );
        (Body::from_stream(chunks), rx)
    }

    #[tokio::test]
    async fn shutdown_interrupts_incomplete_artifact_and_idempotent_json() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let stop = CancellationToken::new();
        let router = build_router(DaemonState::new(
            Arc::clone(&runtime),
            SecurityConfig::new("test", 3000, vec![]),
            0,
            stop.clone(),
        ));
        let mut requests = Vec::new();
        for (path, idempotent) in [
            ("/v1/artifacts", true),
            ("/v1/chats", true),
            ("/v1/chats", false),
        ] {
            let (body, blocked) = partial_body();
            let mut request = post(path, body);
            if !idempotent {
                request.headers_mut().remove("Idempotency-Key");
            }
            requests.push(tokio::spawn(router.clone().oneshot(request)));
            timeout(LIMIT, blocked).await??;
        }
        stop.cancel();
        for request in requests {
            let response = timeout(LIMIT, request).await??.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = to_bytes(response.into_body(), 4096).await?;
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body)?["error"]["code"],
                "runtime_shutting_down"
            );
        }
        let store = runtime.storage().artifacts();
        let partial_id = format!("art_{}", sha256_hex(b"{}"));
        assert!(runtime.list_chats(None, true, 1).await?.is_empty());
        assert!(!store.exists(&partial_id)?);
        assert!(
            std::fs::read_dir(store.root_dir().join(".staging"))?
                .next()
                .is_none()
        );
        assert!(
            runtime
                .storage()
                .settings()
                .get_artifact_meta(&partial_id)
                .await?
                .is_none()
        );
        runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_allows_complete_upload_to_finish_writing() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let stop = CancellationToken::new();
        let router = build_router(DaemonState::new(
            Arc::clone(&runtime),
            SecurityConfig::new("test", 3000, vec![]),
            0,
            stop.clone(),
        ));
        let body = Body::from_stream(stream::once(async move {
            stop.cancel();
            Ok::<_, io::Error>(Bytes::from_static(b"complete"))
        }));
        let response = timeout(LIMIT, router.oneshot(post("/v1/artifacts", body))).await??;
        assert_eq!(response.status(), StatusCode::CREATED);
        let id = format!("art_{}", sha256_hex(b"complete"));
        assert_eq!(runtime.storage().artifacts().read_bytes(&id)?, b"complete");
        assert!(
            runtime
                .storage()
                .settings()
                .get_artifact_meta(&id)
                .await?
                .is_some()
        );
        runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_breaks_blocked_writes_and_preserves_reads() -> anyhow::Result<()> {
        let stop = CancellationToken::new();
        let (socket, mut peer) = tokio::io::duplex(1);
        let mut stream = DrainStream::new(socket, stop.clone());
        stream.write_all(b"a").await?;
        {
            let mut blocked = Box::pin(stream.write_all(b"b"));
            assert!(futures::poll!(&mut blocked).is_pending());
            stop.cancel();
            assert_eq!(
                timeout(LIMIT, blocked).await?.unwrap_err().kind(),
                io::ErrorKind::ConnectionAborted
            );
        }
        let mut byte = [0u8; 1];
        let mut read = Box::pin(stream.read_exact(&mut byte));
        assert!(futures::poll!(&mut read).is_pending());
        peer.write_all(b"r").await?;
        timeout(LIMIT, read).await??;
        assert_eq!(&byte, b"r");
        peer.read_exact(&mut byte).await?;
        assert_eq!(&byte, b"a");
        stream.write_all(b"c").await?;
        peer.read_exact(&mut byte).await?;
        assert_eq!(&byte, b"c");
        Ok(())
    }
}

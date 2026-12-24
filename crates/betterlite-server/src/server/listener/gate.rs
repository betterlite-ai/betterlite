use std::io::{self, IoSlice};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};

use axum::extract::{Request, State};
use axum::http::header::{CONNECTION, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::admission_control::body::guard_body;
use crate::admission_control::in_flight::InFlightRequests;
use crate::admission_control::is_websocket_upgrade;

// the counts uvicorn's concurrency check and request limit read, shared by every connection of one run
pub(crate) struct Gate {
    pub(crate) open: AtomicUsize,
    pub(crate) completed: AtomicU64,
    pub(crate) limit: Option<NonZeroUsize>,
    // a keep-alive of 0 or less ends the connection after each response
    pub(crate) closing: bool,
    pub(crate) in_flight: Arc<InFlightRequests>,
}

impl Gate {
    // uvicorn counts this connection, every idle kept-alive one and every open WebSocket, then the requests still running
    fn full(&self, limit: NonZeroUsize) -> bool {
        self.open.load(Ordering::Acquire) >= limit.get()
            || u64::try_from(limit.get())
                .is_ok_and(|ceiling| self.in_flight.stats().current >= ceiling)
    }
}

// a socket holds one slot from its first poll until it closes, idle kept-alive time included
pub(crate) struct Opened<Transport> {
    transport: Transport,
    gate: Arc<Gate>,
}

impl<Transport> Opened<Transport> {
    pub(crate) fn count(gate: Arc<Gate>, transport: Transport) -> Self {
        gate.open.fetch_add(1, Ordering::AcqRel);
        Self { transport, gate }
    }
}

impl<Transport> Drop for Opened<Transport> {
    fn drop(&mut self) {
        self.gate.open.fetch_sub(1, Ordering::AcqRel);
    }
}

// hyper moves the transport into the upgraded socket at a 101, so an open WebSocket keeps its slot as uvicorn's websocket protocol stays in the connections set
impl<Transport: AsyncRead + Unpin> AsyncRead for Opened<Transport> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.transport).poll_read(cx, buf)
    }
}

impl<Transport: AsyncWrite + Unpin> AsyncWrite for Opened<Transport> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.transport).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.transport).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.transport).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.transport).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.transport.is_write_vectored()
    }
}

// uvicorn's on_response_complete: a response counts once its body is sent or dropped
struct Completed {
    gate: Arc<Gate>,
}

impl Drop for Completed {
    fn drop(&mut self) {
        self.gate.completed.fetch_add(1, Ordering::AcqRel);
    }
}

// every request passes here as its headers arrive, before routing and admission; uvicorn hands an upgrade off before it checks or counts
pub(crate) async fn admit(State(gate): State<Arc<Gate>>, request: Request, next: Next) -> Response {
    let upgrade = is_websocket_upgrade(&request);
    let mut response = if !upgrade && gate.limit.is_some_and(|limit| gate.full(limit)) {
        tracing::warn!("Exceeded concurrency limit.");
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (CONTENT_TYPE, "text/plain; charset=utf-8"),
                (CONNECTION, "close"),
            ],
            "Service Unavailable",
        )
            .into_response()
    } else {
        next.run(request).await
    };
    // uvicorn's websocket protocol closes a refused upgrade, and hyper would mark a 101 close too, so this header does it
    if (upgrade || gate.closing) && response.status() != StatusCode::SWITCHING_PROTOCOLS {
        response
            .headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
    if upgrade {
        return response;
    }
    guard_body(
        response,
        Completed {
            gate: Arc::clone(&gate),
        },
    )
}

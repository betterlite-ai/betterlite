use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use http_body::{Body as HttpBody, Frame, SizeHint};
use tokio::sync::Semaphore;

use crate::admission_control::in_flight::InFlightRequests;
use crate::server::MAX_CONNECTIONS;

pub(crate) struct Gate {
    pub(crate) slots: Arc<Semaphore>,
    pub(crate) completed: AtomicU64,
    pub(crate) max_requests: Option<i128>,
    pub(crate) limit: Option<NonZeroUsize>,
    pub(crate) in_flight: Arc<InFlightRequests>,
}

impl Gate {
    fn full(&self, limit: NonZeroUsize) -> bool {
        let open = MAX_CONNECTIONS.saturating_sub(self.slots.available_permits());
        open >= limit.get()
            || u64::try_from(limit.get())
                .is_ok_and(|ceiling| self.in_flight.stats().current >= ceiling)
    }
}

// Match admission_control's private handshake check, including the last Connection and singleton handshake headers.
fn websocket(request: &Request) -> bool {
    let headers = request.headers();
    let single = |name| {
        let mut values = headers.get_all(name).iter();
        let value = values.next()?;
        values.next().is_none().then_some(value.as_bytes())
    };
    let connection = headers.get_all(header::CONNECTION).iter().next_back();
    request.method() == Method::GET
        && connection.is_some_and(|value| {
            value
                .as_bytes()
                .split(|byte| *byte == b',')
                .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"upgrade"))
        })
        && single(header::UPGRADE).is_some_and(|name| name.eq_ignore_ascii_case(b"websocket"))
        && single(header::SEC_WEBSOCKET_VERSION) == Some(b"13".as_slice())
        && single(header::SEC_WEBSOCKET_KEY)
            .is_some_and(|key| STANDARD.decode(key).is_ok_and(|bytes| bytes.len() == 16))
}

pub(crate) async fn admit(State(gate): State<Arc<Gate>>, request: Request, next: Next) -> Response {
    if gate.limit.is_none() && gate.max_requests.is_none() || websocket(&request) {
        return next.run(request).await;
    }
    let response = if gate.limit.is_some_and(|limit| gate.full(limit)) {
        tracing::warn!("Exceeded concurrency limit.");
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONNECTION, "close")],
            "Service Unavailable",
        )
            .into_response()
    } else {
        next.run(request).await
    };
    if gate.max_requests.is_some() {
        response.map(|body| Body::new(CountedBody { body, gate }))
    } else {
        response
    }
}

// Hyper drops the body on completion, on a client disconnect and for responses without frames.
struct CountedBody {
    body: Body,
    gate: Arc<Gate>,
}

impl Drop for CountedBody {
    fn drop(&mut self) {
        self.gate.completed.fetch_add(1, Ordering::AcqRel);
    }
}

impl HttpBody for CountedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

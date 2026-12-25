use std::convert::Infallible;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_stream::stream;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use tokio::sync::Notify;

use crate::app::inference::tests::booted_proxy::ANSWER;

const CHAT: &str = "/v1/chat/completions";
const FIRST_CHUNK: &str = "data: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n";
const STREAMED: &str = "data: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello.\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":3,\"total_tokens\":12}}\n\ndata: [DONE]\n\n";

// the provider's first call, held until the test lets it go; later calls answer at once
#[derive(Clone, Default)]
pub(super) struct Hold {
    pub(super) arrived: Arc<Notify>,
    pub(super) release: Arc<Notify>,
    pub(super) taken: Arc<AtomicBool>,
}

async fn held_answer(State(hold): State<Hold>) -> impl IntoResponse {
    if !hold.taken.swap(true, Ordering::SeqCst) {
        hold.arrived.notify_one();
        hold.release.notified().await;
    }
    ([(CONTENT_TYPE, "application/json")], ANSWER)
}

pub(super) fn held_provider(hold: &Hold) -> Router {
    Router::new()
        .route(CHAT, post(held_answer))
        .with_state(hold.clone())
}

// a first call streams one chunk and never ends, as a provider still generating does; later calls answer at once
fn streaming_or_answer(first: bool) -> Response {
    if !first {
        return ([(CONTENT_TYPE, "application/json")], ANSWER).into_response();
    }
    let body = stream! {
        yield Ok::<_, Infallible>(FIRST_CHUNK);
        pending::<()>().await;
    };
    (
        [(CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(body),
    )
        .into_response()
}

pub(super) fn stream_provider() -> Router {
    let taken = Arc::new(AtomicBool::new(false));
    Router::new().route(
        CHAT,
        post(move || {
            let first = !taken.swap(true, Ordering::SeqCst);
            async move { streaming_or_answer(first) }
        }),
    )
}

// a finished stream whose last event carries the usage the success charge settles
pub(super) fn streamed_provider() -> Router {
    Router::new().route(
        CHAT,
        post(|| async { ([(CONTENT_TYPE, "text/event-stream")], STREAMED) }),
    )
}

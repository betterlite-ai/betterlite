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

use crate::app::inference::tests::booted_proxy::{ANSWER, CHAT};

const FIRST_CHUNK: &str = "data: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n";
const STREAMED: &str = "data: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello.\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":3,\"total_tokens\":12}}\n\ndata: [DONE]\n\n";
// the compaction summary, with usage of its own beside the parent call's 7 tokens
const SUMMARY: &str = r#"{"id":"chatcmpl-limit-summary","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini-2024-07-18","choices":[{"index":0,"message":{"role":"assistant","content":"<summary>short</summary>"},"finish_reason":"stop"}],"usage":{"prompt_tokens":41,"completion_tokens":5,"total_tokens":46}}"#;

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

// what a provider's first call answers; every later call gets ANSWER at once
#[derive(Clone, Copy)]
pub(super) enum First {
    // one chunk of a stream that never ends, as a provider still generating does
    EndlessStream,
    // compact_20260112 calls the summary model before the parent's own call
    Summary,
}

fn first_answer(first: First) -> Response {
    match first {
        First::EndlessStream => {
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
        First::Summary => ([(CONTENT_TYPE, "application/json")], SUMMARY).into_response(),
    }
}

pub(super) fn first_then_answer(first: First) -> Router {
    let taken = Arc::new(AtomicBool::new(false));
    Router::new().route(
        CHAT,
        post(move || {
            let answer = if taken.swap(true, Ordering::SeqCst) {
                ([(CONTENT_TYPE, "application/json")], ANSWER).into_response()
            } else {
                first_answer(first)
            };
            async move { answer }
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

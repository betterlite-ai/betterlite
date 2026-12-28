use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_stream::stream;
use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_openai::chat::ChatRequest;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::WAIT;
use crate::app::inference::tests::booted_proxy::{ANSWER, CHAT, read};

const FIRST_CHUNK: &str = "data: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n";
const STREAMED: &str = "data: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello.\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":3,\"total_tokens\":12}}\n\ndata: [DONE]\n\n";
// the compaction summary, with usage of its own beside the parent call's 7 tokens
const SUMMARY: &str = r#"{"id":"chatcmpl-limit-summary","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini-2024-07-18","choices":[{"index":0,"message":{"role":"assistant","content":"<summary>short</summary>"},"finish_reason":"stop"}],"usage":{"prompt_tokens":41,"completion_tokens":5,"total_tokens":46}}"#;

// the provider's first call, held until the test lets it go; later calls answer at once
#[derive(Clone, Default)]
pub(super) struct Hold {
    pub(super) arrived: Arc<Notify>,
    pub(super) release: Arc<Notify>,
}

impl Hold {
    async fn pause(&self) {
        self.arrived.notify_one();
        timeout(WAIT, self.release.notified()).await.unwrap();
    }

    pub(super) async fn finish(&self, mut pending: JoinSet<Response>) {
        self.release.notify_one();
        let response = timeout(WAIT, pending.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let answer = timeout(WAIT, read(response)).await.unwrap();
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    }
}

#[derive(Clone)]
pub(super) enum First {
    Held(Hold),
    Stream(Hold),
}

async fn first_answer(first: First) -> Response {
    match first {
        First::Held(hold) => {
            hold.pause().await;
            ([(CONTENT_TYPE, "application/json")], ANSWER).into_response()
        }
        First::Stream(hold) => {
            let body = stream! {
                yield Ok::<_, Infallible>(FIRST_CHUNK);
                hold.pause().await;
            };
            (
                [(CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(body),
            )
                .into_response()
        }
    }
}

pub(super) fn first_then_answer(first: First) -> Router {
    let taken = Arc::new(AtomicBool::new(false));
    Router::new().route(
        CHAT,
        post(move || async move {
            if taken.swap(true, Ordering::SeqCst) {
                ([(CONTENT_TYPE, "application/json")], ANSWER).into_response()
            } else {
                first_answer(first).await
            }
        }),
    )
}

pub(super) fn compaction_provider(output_caps: Arc<Mutex<Vec<Option<u32>>>>) -> Router {
    Router::new().route(
        CHAT,
        post(move |Json(request): Json<ChatRequest>| async move {
            let first = {
                let mut caps = output_caps.lock().unwrap();
                caps.push(request.max_tokens);
                caps.len() == 1
            };
            let reply = if first { SUMMARY } else { ANSWER };
            ([(CONTENT_TYPE, "application/json")], reply)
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

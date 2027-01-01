use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_core::operation::chat::{ChatCompletionAnswer, ChatStreamAnswer};
use betterlite_http::error::StreamReadError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, finish_stream};
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget};
use crate::app::inference::response_cache::{Found, cache_step, stored_chat};
use crate::app::inference::success_logging::dispatch::{SuccessEntry, spawn_success_dispatch};

use super::answer::completion_response;
use super::failure::internal_failure;
use super::streaming::render::render_stream;
use super::{CallContext, ChatRouteState, PreparedChat};

const CACHE_KEY_HEADER: &str = "x-litellm-cache-key";
const DONE_FRAME: &[u8] = b"data: [DONE]\n\n";

// a hit answered on the route's own path, or the request going upstream with the attempt that stores its answer
pub(super) enum Cached {
    Answered(Response),
    Call(Box<PreparedChat>),
}

// the client decorator's lookup before the call; only a stepped request has the hooked data the key is built from
pub(super) async fn cached_chat(
    state: &ChatRouteState,
    mut prepared: PreparedChat,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
) -> Cached {
    let Some(mut attempt) = chat_attempt(state, &prepared, deployment).await else {
        return Cached::Call(Box::new(prepared));
    };
    match attempt.found().await {
        Found::Hit { answer, cache_key } => {
            let mut response =
                Box::pin(hit_response(state, prepared, deployment, call, answer)).await;
            // get_custom_headers reads the key the handler stamped on the cached result's hidden params
            if let Some(value) = cache_key.and_then(|key| HeaderValue::try_from(key).ok()) {
                response.headers_mut().insert(CACHE_KEY_HEADER, value);
            }
            Cached::Answered(response)
        }
        Found::Skipped | Found::Miss | Found::Embeddings { .. } => {
            if let Some(stepped) = prepared.stepped.as_mut() {
                stepped.cache = Some(attempt);
            }
            Cached::Call(Box::new(prepared))
        }
    }
}

// a hit goes out through the same answer path as the provider's reply, with no upstream headers or time
async fn hit_response(
    state: &ChatRouteState,
    prepared: PreparedChat,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
    answer: CachedAnswer,
) -> Response {
    match answer.shape {
        AnswerShape::Body(body) => match serde_json::to_vec(&body) {
            Ok(encoded) => {
                let replayed = ChatCompletionAnswer {
                    body: encoded,
                    upstream_headers: HeaderMap::new(),
                    upstream_time: Duration::ZERO,
                };
                Box::pin(completion_response(replayed, deployment, call, prepared)).await
            }
            Err(error) => internal_failure(&error.to_string(), call, Some(deployment)),
        },
        AnswerShape::Chunks(chunks) => {
            let replayed = ChatStreamAnswer {
                body: replayed_frames(&chunks),
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            };
            Box::pin(render_stream(replayed, deployment, call, state, prepared)).await
        }
        // only an Anthropic Messages call replays cached stream events
        AnswerShape::Events(_) => internal_failure(
            "a chat cache hit carried Messages stream events",
            call,
            Some(deployment),
        ),
    }
}

async fn chat_attempt(
    state: &ChatRouteState,
    prepared: &PreparedChat,
    deployment: &ChatDeployment,
) -> Option<Box<CacheAttempt>> {
    let stepped = prepared.stepped.as_ref()?;
    let step = cache_step(&state.cache, &stepped.server).await?;
    step.begin(AttemptInput {
        call_type: CachingSupportedCallType::Acompletion,
        target: CallTarget::Routed(deployment),
        data: &stepped.hooked.data,
        logging: Some(Arc::clone(&stepped.hooked.logging)),
    })
}

// the replayed chunks as the provider's SSE frames, so the stream generator handles a hit like any provider stream
fn replayed_frames(chunks: &[JsonObject]) -> BoxStream<'static, Result<Vec<u8>, StreamReadError>> {
    let mut frames = Vec::with_capacity(chunks.len().saturating_add(1));
    for chunk in chunks {
        let Ok(encoded) = serde_json::to_vec(chunk) else {
            continue;
        };
        let mut frame = b"data: ".to_vec();
        frame.extend_from_slice(&encoded);
        frame.extend_from_slice(b"\n\n");
        frames.push(Ok(frame));
    }
    frames.push(Ok(DONE_FRAME.to_vec()));
    stream::iter(frames).boxed()
}

// the non-streamed answer goes into the cache before the post-call hook rewrites it, as wrapper_async stores the call's result
pub(super) fn store_answer(prepared: &PreparedChat, answer: &ChatCompletionAnswer) {
    let Some(cache) = prepared
        .stepped
        .as_ref()
        .and_then(|step| step.cache.as_ref())
    else {
        return;
    };
    match serde_json::from_slice::<JsonObject>(&answer.body) {
        Ok(body) => cache.store(&stored_chat(body)),
        Err(error) => tracing::warn!(%error, "the answer was not stored in the response cache"),
    }
}

// The cache recorded the assembled answer before replay. Only the log gets its hidden cache verdict.
pub(crate) fn cached_reply(logging: &Mutex<LoggingState>, hidden: JsonObject) -> Option<Json> {
    let original = logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .model_call_details
        .get("original_response")
        .cloned();
    let Some(Json::Object(mut body)) = original else {
        return None;
    };
    body.insert("_hidden_params".to_owned(), Json::Object(hidden));
    Some(Json::Object(body))
}

// A replay has no provider stream to finish. Use the complete cached answer, even when the wire omits usage.
pub(super) async fn finish_chat(end: &StreamEnd, hidden: &JsonObject) {
    if hidden.get("cache_hit") != Some(&Json::Bool(true)) {
        return finish_stream(end).await;
    }
    let Some(logged) = &end.logging.logged else {
        return;
    };
    let Some(body) = cached_reply(&logged.state, hidden.clone()) else {
        return finish_stream(end).await;
    };
    let parked = logged
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .park_assembled(body.clone(), Some(true));
    if parked {
        return;
    }
    let request = SuccessRequest {
        result: SuccessResult::Chat(body),
        start_time: None,
        end_time: None,
        cache_hit: Some(true),
        prefer_async_handlers: true,
        standard_logging_object: None,
        guardrail_snapshot: None,
    };
    let state = Arc::clone(&logged.state);
    if let Err(error) = spawn_success_dispatch(
        &logged.success,
        &end.tracker,
        state,
        request,
        SuccessEntry::Dispatch,
    ) {
        tracing::warn!(%error, "the replayed chat stream was not logged");
    }
}

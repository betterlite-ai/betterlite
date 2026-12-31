use crate::app::inference::sdk_hooks::selected::AdapterError;
use betterlite_cache::replay::{ReplayConversions as _, ReplayRequest, stream_replay_requested};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_hook_policy::agentic::get_agentic_loop_settings;
use betterlite_core::api::responses_stream_hooks::cache::converted_stream_requested;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_core::operation::chat::{ChatCompletionAnswer, ChatStreamAnswer};
use betterlite_http::error::HttpError;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer, GatewayReplay};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget};
use crate::app::inference::response_cache::{Found, cache_step, stored_chat};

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
    let shape = match replay_shape(&prepared, deployment, answer.shape) {
        Ok(shape) => shape,
        Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
    };
    match shape {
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
            if let Some(sdk) = prepared.stepped.as_ref().and_then(|step| step.sdk.as_ref()) {
                sdk.gateway.sync_stream(true);
            }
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
        data: stepped
            .sdk
            .as_ref()
            .map_or(&stepped.hooked.data, |sdk| &sdk.cache_data),
        logging: Some(Arc::clone(&stepped.hooked.logging)),
    })
}

// the replayed chunks as the provider's SSE frames, so the stream generator handles a hit like any provider stream
pub(crate) fn replayed_frames(
    chunks: &[JsonObject],
) -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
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

fn replay_shape(
    prepared: &PreparedChat,
    deployment: &ChatDeployment,
    shape: AnswerShape,
) -> Result<AnswerShape, AdapterError> {
    let Some(sdk) = prepared.stepped.as_ref().and_then(|step| step.sdk.as_ref()) else {
        return Ok(shape);
    };
    let replay = ReplayRequest {
        stream: prepared.request.stream,
        converted_stream_requested: converted_stream_requested(&sdk.request),
        agentic_loop_depth: get_agentic_loop_settings(&sdk.request)
            .ok()
            .and_then(|policy| u32::try_from(policy.depth).ok())
            .unwrap_or(1),
        model: &deployment.litellm_model,
        custom_llm_provider: None,
        elapsed: Duration::ZERO,
    };
    if let AnswerShape::Body(body) = &shape
        && stream_replay_requested(&replay)
    {
        let cached = transcode(body)?;
        let answer = GatewayReplay.stream_wrapper(&cached, true, replay.model, "")?;
        return Ok(answer.shape);
    }
    Ok(shape)
}

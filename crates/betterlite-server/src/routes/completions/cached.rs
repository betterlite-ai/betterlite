use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_core::operation::text_completion::TextCompletionResult;
use betterlite_core::operation::text_stream::{TextStreamFailure, TextStreamResult};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_openai::text_completion_response::CompletionResponse;
use chrono::Utc;
use futures_util::StreamExt as _;
use futures_util::stream;

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget};
use crate::app::inference::response_cache::{Found, cache_step};
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::routes::chat::call_hooks::{Hooked, RouteCall};
use crate::state::ServerState;

use super::answer::{Answered, Stamped, completion_answer, stamp_metadata};
use super::error::internal_failure;
use super::hidden::deployment_hidden;
use super::{CompletionState, execute, streaming};

const CACHE_KEY_HEADER: &str = "x-litellm-cache-key";
const CHAT_CHUNK_OBJECT: &str = "chat.completion.chunk";

// the client decorator over atext_completion: a hit answers without the provider, anything else calls it with the attempt that stores the answer
pub(super) async fn cached_call(
    state: &CompletionState,
    request: CompletionRequest,
    deployment: &ChatDeployment,
    mut call: RouteCall<'_>,
    kwargs: &JsonMap,
) -> Response {
    let streaming = request.stream == Some(true);
    let logging = call.stepped.as_ref().map(|step| &step.logging);
    call.exit = match SuccessExit::for_step(&state.state, logging, streaming).await {
        Ok(exit) => exit,
        Err(error) => return internal_failure(&error.to_string(), call.id, call.include_call_id),
    };
    let Some(mut attempt) = completion_attempt(state, deployment, &call, kwargs).await else {
        return Box::pin(execute(state, request, deployment, call, None)).await;
    };
    match attempt.found().await {
        Found::Hit {
            mut answer,
            cache_key,
        } => {
            // the caching handler stamps the key on the cached result's hidden params, where the log's cache_key reads it
            if let Some(key) = &cache_key {
                let stamped = Json::Text(key.clone());
                answer.hidden.insert("cache_key".to_owned(), stamped);
            }
            let asked_model = request.model;
            let hit = hit_response(answer, deployment, call, asked_model, state);
            let mut response = Box::pin(hit).await;
            // get_custom_headers reads the key the handler stamped on the cached result's hidden params
            if let Some(value) = cache_key.and_then(|key| HeaderValue::try_from(key).ok()) {
                response.headers_mut().insert(CACHE_KEY_HEADER, value);
            }
            response
        }
        Found::Skipped | Found::Miss | Found::Embeddings { .. } => {
            Box::pin(execute(state, request, deployment, call, Some(attempt))).await
        }
    }
}

// only a stepped request has the hooked data the key is built from
async fn completion_attempt(
    state: &CompletionState,
    deployment: &ChatDeployment,
    call: &RouteCall<'_>,
    kwargs: &JsonMap,
) -> Option<Box<CacheAttempt>> {
    let stepped = call.stepped.as_ref()?;
    let step = cache_step(&state.cache, &state.state).await?;
    step.begin(AttemptInput {
        call_type: CachingSupportedCallType::AtextCompletion,
        target: CallTarget::Routed(deployment),
        data: kwargs,
        logging: Some(Arc::clone(&stepped.logging)),
    })
}

// The cache recorded the assembled answer before replay. Only the log gets its hidden cache verdict.
fn cached_reply(logging: &Mutex<LoggingState>, hidden: JsonObject) -> Option<Json> {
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

// the caching handler answers a text hit as a TextCompletionResponse and runs update_response_metadata over it before its callbacks
async fn log_text_hit(
    exit: &SuccessExit,
    step: &Hooked,
    hidden: JsonObject,
    deployment: &ChatDeployment,
    server: &ServerState,
) -> Result<(), serde_json::Error> {
    let Some(mut body) = cached_reply(&step.logging, hidden) else {
        return Ok(());
    };
    let answered_at = Utc::now().fixed_offset();
    let stamped = Stamped {
        step,
        deployment,
        model: None,
        end: answered_at,
    };
    Box::pin(stamp_metadata(server, &mut body, stamped)).await?;
    let reply = FullReply {
        result: SuccessResult::Typed(body),
        answered_at,
    };
    exit.log_full_reply(&step.logging, reply);
    Ok(())
}

// A replay has no upstream stream to finish. Log its cached chat response only when the client drains it.
fn replay_stream(
    chunks: Vec<JsonObject>,
    call: &RouteCall<'_>,
    hidden: JsonObject,
) -> TextStreamResult {
    let logging = call.stepped.as_ref().map(|step| Arc::clone(&step.logging));
    let start = (chunks.into_iter(), call.exit.clone(), logging, hidden);
    let replayed = stream::unfold(start, |(mut pending, exit, state, params)| async move {
        if let Some(chunk) = pending.next() {
            let item = Ok::<Json, TextStreamFailure>(Json::Object(chunk));
            return Some((item, (pending, exit, state, params)));
        }
        if let (Some(success), Some(shared)) = (exit, state)
            && let Some(body) = cached_reply(&shared, params)
        {
            let reply = FullReply {
                result: SuccessResult::Chat(body),
                answered_at: Utc::now().fixed_offset(),
            };
            success.log_full_reply(&shared, reply);
        }
        None
    });
    TextStreamResult {
        body: replayed.boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    }
}

// a hit goes out through the route's own answer path, with no upstream headers or time
async fn hit_response(
    answer: CachedAnswer,
    deployment: &ChatDeployment,
    mut call: RouteCall<'_>,
    asked_model: Option<String>,
    state: &CompletionState,
) -> Response {
    let body = match answer.shape {
        AnswerShape::Body(body) => body,
        AnswerShape::Chunks(chunks) => {
            let stream = replay_stream(chunks, &call, answer.hidden);
            return streaming::render(stream, deployment, &call, None).await;
        }
        // only an Anthropic Messages call replays cached stream events
        AnswerShape::Events(_) => {
            return internal_failure("a cached Messages stream", call.id, call.include_call_id);
        }
    };
    let decoded = serde_json::to_value(Json::Object(body))
        .and_then(serde_json::from_value::<CompletionResponse>);
    let response = match decoded {
        Ok(response) => response,
        Err(error) => return internal_failure(&error.to_string(), call.id, call.include_call_id),
    };
    // the hit logs itself ahead of the post-call hook, so the answer path gets no exit to log on
    if let Some(step) = &call.stepped
        && let Some(exit) = call.exit.take()
    {
        let mut hidden = answer.hidden;
        deployment_hidden(&mut hidden, deployment, &state.state);
        let logged = log_text_hit(&exit, step, hidden, deployment, &state.state);
        if let Err(error) = Box::pin(logged).await {
            return internal_failure(&error.to_string(), call.id, call.include_call_id);
        }
    }
    let replayed = TextCompletionResult {
        response: Box::new(response),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    let reply = Answered {
        result: replayed,
        alias: asked_model,
    };
    let endpoint = CompletionEndpoint::Text;
    Box::pin(completion_answer(reply, endpoint, deployment, call, state)).await
}

// wrapper_async stores the call's result before the proxy names the client's model on it
pub(super) fn store_completion(attempt: Option<&CacheAttempt>, result: &TextCompletionResult) {
    let Some(cache) = attempt else {
        return;
    };
    match serde_json::to_value(&result.response).and_then(serde_json::from_value::<Json>) {
        Ok(body) => cache.store(&CacheableResult::TextCompletion(body)),
        Err(error) => tracing::warn!(%error, "the answer was not stored in the response cache"),
    }
}

// a missed stream feeds every chunk to the attempt, which stores the assembled answer after the last one
pub(super) fn storing(
    stream: TextStreamResult,
    attempt: Option<Box<CacheAttempt>>,
) -> TextStreamResult {
    let Some(mut cache) = attempt else {
        return stream;
    };
    let TextStreamResult {
        body,
        upstream_headers,
        upstream_time,
    } = stream;
    let fed = body.map(move |item| {
        if let Ok(chunk) = &item {
            cache.stream_chunk(chat_chunk(chunk));
        }
        item
    });
    TextStreamResult {
        body: fed.boxed(),
        upstream_headers,
        upstream_time,
    }
}

// the caching handler sits under TextCompletionStreamWrapper, so it buffers the chat chunks CustomStreamWrapper yields
fn chat_chunk(chunk: &Json) -> Json {
    let Json::Object(fields) = chunk else {
        return chunk.clone();
    };
    let mut converted = fields.clone();
    converted.insert(
        "object".to_owned(),
        Json::Text(CHAT_CHUNK_OBJECT.to_owned()),
    );
    if let Some(Json::List(choices)) = fields.get("choices") {
        let deltas = choices.iter().map(delta_choice).collect();
        converted.insert("choices".to_owned(), Json::List(deltas));
    }
    Json::Object(converted)
}

// handle_openai_text_completion_chunk: a choice's text becomes its delta's content
fn delta_choice(choice: &Json) -> Json {
    let Json::Object(fields) = choice else {
        return choice.clone();
    };
    let mut converted = fields.clone();
    let text = converted.shift_remove("text").unwrap_or(Json::Null);
    let mut delta = JsonObject::new();
    delta.insert("content".to_owned(), text);
    converted.insert("delta".to_owned(), Json::Object(delta));
    Json::Object(converted)
}

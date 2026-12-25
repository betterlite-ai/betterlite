use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_core::message_utilities::response_streams::StreamError;
use betterlite_core::operation::text_completion::TextCompletionResult;
use betterlite_core::operation::text_stream::TextStreamResult;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_openai::text_completion_response::CompletionResponse;
use futures_util::StreamExt as _;
use futures_util::stream;

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget};
use crate::app::inference::response_cache::{Found, cache_step};
use crate::routes::chat::call_hooks::RouteCall;

use super::answer::completion_answer;
use super::error::internal_failure;
use super::{CompletionState, execute, streaming};

const CACHE_KEY_HEADER: &str = "x-litellm-cache-key";
const CHAT_CHUNK_OBJECT: &str = "chat.completion.chunk";

// the client decorator over atext_completion: a hit answers without the provider, anything else calls it with the attempt that stores the answer
pub(super) async fn cached_call(
    state: &CompletionState,
    request: CompletionRequest,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
) -> Response {
    let Some(mut attempt) = completion_attempt(state, deployment, &call).await else {
        return Box::pin(execute(state, request, deployment, call, None)).await;
    };
    match attempt.found().await {
        Found::Hit { answer, cache_key } => {
            let asked_model = request.model;
            let mut response = Box::pin(hit_response(answer, deployment, call, asked_model)).await;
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
) -> Option<Box<CacheAttempt>> {
    let stepped = call.stepped.as_ref()?;
    let step = cache_step(&state.cache, &state.state).await?;
    step.begin(AttemptInput {
        call_type: CachingSupportedCallType::AtextCompletion,
        target: CallTarget::Routed(deployment),
        data: &stepped.data,
        logging: Some(Arc::clone(&stepped.logging)),
    })
}

// a hit goes out through the route's own answer path, with no upstream headers or time
async fn hit_response(
    answer: CachedAnswer,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
    asked_model: Option<String>,
) -> Response {
    let body = match answer.shape {
        AnswerShape::Body(body) => body,
        AnswerShape::Chunks(chunks) => {
            let replayed = chunks
                .into_iter()
                .map(|chunk| Ok::<Json, StreamError>(Json::Object(chunk)));
            let stream = TextStreamResult {
                body: stream::iter(replayed).boxed(),
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            };
            return streaming::render(stream, deployment, &call).await;
        }
        // only an Anthropic Messages call replays cached stream events
        AnswerShape::Events(_) => {
            return internal_failure("a cached Messages stream", call.id, call.include_call_id);
        }
    };
    let decoded = serde_json::to_value(Json::Object(body))
        .and_then(serde_json::from_value::<CompletionResponse>);
    let mut response = match decoded {
        Ok(response) => response,
        Err(error) => return internal_failure(&error.to_string(), call.id, call.include_call_id),
    };
    // common_request_processing._override_openai_response_model answers the model the client named
    if let Some(model) = asked_model {
        response.model = Some(model);
    }
    let replayed = TextCompletionResult {
        response: Box::new(response),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    Box::pin(completion_answer(
        replayed,
        CompletionEndpoint::Text,
        deployment,
        call,
    ))
    .await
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

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_request_policy::bytes::check_response_size;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::chat::response::PROVIDER_MODEL;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;
use futures_util::stream::iter;

use super::stream::stream_answer;
use super::{Answering, logged_headers};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::inference::json_tail::{PipelineError, hooked_headers};
use crate::app::inference::router_routing::failure::stream_failure;
use crate::messages_call::batch::{BatchAnswer, BatchAnswers};
use crate::messages_call::outcome::MessagesOutcome;
use crate::proxy_logging::state::route_hooks::post_call_success_hook;
use crate::sse_data_generator::types::StreamFailure;
use crate::stream_chunks::StreamItem;

// LiteLLM's async_data_generator fails on the list's missing __aiter__ before its first chunk
const LIST_STREAM: &str = "a batch completion answers a list, which cannot be streamed";

// jsonable_encoder's model_dump(mode="json") keeps these nulls, which the single answer's exclude_none drops
const RESPONSE_NULLS: [&str; 3] = ["system_fingerprint", "moderation", "service_tier"];
const MESSAGE_NULLS: [&str; 2] = ["tool_calls", "function_call"];
// Usage's two detail objects, and every field CompletionTokensDetailsWrapper and PromptTokensDetailsWrapper declare
const COMPLETION_DETAILS: &str = "completion_tokens_details";
const PROMPT_DETAILS: &str = "prompt_tokens_details";
const COMPLETION_DETAIL_NULLS: [&str; 7] = [
    "accepted_prediction_tokens",
    "audio_tokens",
    "reasoning_tokens",
    "rejected_prediction_tokens",
    "text_tokens",
    "image_tokens",
    "video_tokens",
];
const PROMPT_DETAIL_NULLS: [&str; 5] = [
    "audio_tokens",
    "cached_tokens",
    "text_tokens",
    "image_tokens",
    "video_tokens",
];

// a streaming request hands the list to the stream generator, which fails on it before its first chunk, so every stream the list holds is dropped unread
pub(super) async fn list_answer(
    answering: &Answering<'_>,
    data: &mut JsonMap,
    answers: BatchAnswers,
    streaming: bool,
) -> Result<Response, LlmApiFailure> {
    let list = if streaming {
        drop(answers);
        None
    } else {
        listed(answers)
    };
    if let Some(answered) = list {
        return Box::pin(json_list(answering, data, answered)).await;
    }
    let failure = stream_failure(LIST_STREAM.to_owned());
    let failing = iter([Err::<StreamItem, StreamFailure>(failure)]).boxed();
    Box::pin(stream_answer(answering, data, failing, JsonMap::new())).await
}

// abatch_completion's list as FastAPI encodes it: one item per model, or one list per message list; None once an item is a stream
fn listed(answers: BatchAnswers) -> Option<JsonValue> {
    match answers {
        BatchAnswers::Single(items) => items_value(items),
        BatchAnswers::Grouped(lists) => lists
            .into_iter()
            .map(items_value)
            .collect::<Option<Vec<_>>>()
            .map(JsonValue::Array),
    }
}

// chat_completion returns the list as it is, after the success hook; a list carries no _hidden_params, so the headers read none
async fn json_list(
    answering: &Answering<'_>,
    data: &mut JsonMap,
    list: JsonValue,
) -> Result<Response, LlmApiFailure> {
    let tail = &answering.tail;
    let logging = &tail.state.shared.proxy_logging;
    let answered = post_call_success_hook(logging, data, tail.key, list).await?;
    let custom = logged_headers(answering, data, &JsonMap::new(), None)?;
    let headers = hooked_headers(tail, data, &answered, custom).await;
    // check_response_size_is_safe over the encoded list, as the single answer's tail runs it
    let encoded = serde_json::to_vec(&answered).map_err(PipelineError::from)?;
    let policy = &tail.state.config.sections.auth_request_policy;
    check_response_size(&encoded, policy.max_response_size_mb)
        .map_err(|error| LlmApiFailure::Proxy(Box::new(error.into_proxy_exception())))?;
    Ok((headers, Json(answered)).into_response())
}

fn items_value(items: Vec<BatchAnswer>) -> Option<JsonValue> {
    items
        .into_iter()
        .map(|item| match item {
            BatchAnswer::Answer(MessagesOutcome::Message { body, hidden }) => {
                Some(JsonValue::Object(dumped(body, &hidden)))
            }
            BatchAnswer::Failed(fields) => Some(JsonValue::Object(fields)),
            BatchAnswer::Answer(MessagesOutcome::Stream { .. }) => None,
        })
        .collect::<Option<Vec<_>>>()
        .map(JsonValue::Array)
}

// An item is the whole ModelResponse with its unset fields as null, and never its _hidden_params
fn dumped(mut body: JsonMap, hidden: &JsonMap) -> JsonMap {
    // _override_openai_response_model skips a list, so an item keeps the model the provider answered with
    if let Some(JsonValue::String(model)) = hidden.get(PROVIDER_MODEL) {
        body.insert("model".to_owned(), JsonValue::String(model.clone()));
    }
    fill(&mut body, &RESPONSE_NULLS);
    if let Some(JsonValue::Object(usage)) = body.get_mut("usage") {
        fill(usage, &[COMPLETION_DETAILS, PROMPT_DETAILS]);
        let details = [
            (COMPLETION_DETAILS, &COMPLETION_DETAIL_NULLS[..]),
            (PROMPT_DETAILS, &PROMPT_DETAIL_NULLS[..]),
        ];
        for (name, nulls) in details {
            if let Some(JsonValue::Object(fields)) = usage.get_mut(name) {
                fill(fields, nulls);
            }
        }
    }
    if let Some(JsonValue::Array(choices)) = body.get_mut("choices") {
        for choice in choices {
            if let Some(JsonValue::Object(message)) = choice.get_mut("message") {
                fill(message, &MESSAGE_NULLS);
            }
        }
    }
    body
}

fn fill(fields: &mut JsonMap, names: &[&str]) {
    for name in names {
        fields.entry(*name).or_insert(JsonValue::Null);
    }
}

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json as JsonBody;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::text_stream::TextStreamResult;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use futures_util::StreamExt as _;
use futures_util::stream;
use serde::Serialize;
use uuid::Uuid;

use super::error::{FailureAnswer, internal_failure, render};
use super::streaming;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::RouteCall;
use crate::routes::chat::call_hooks::failure::{RaisedAt, hook_exception};

// TextCompletionResponse() as the completion handler's guardrail branches fill it
#[derive(Serialize)]
struct BlockedCompletion {
    id: String,
    object: &'static str,
    created: u64,
    model: Option<String>,
    choices: [BlockedChoice; 1],
    // a post-call block reports the usage the blocked answer carried, so it passes through as the provider wrote it
    usage: JsonValue,
}

#[derive(Serialize)]
struct BlockedChoice {
    finish_reason: Option<&'static str>,
    index: u32,
    text: String,
    logprobs: Option<JsonValue>,
}

// the completion handler's ModifyResponseException and RejectedRequestError branches answer the block as a completion; any other hook error goes through the except clause
pub(super) async fn hook_answer(
    error: ProxyHookError,
    stream: bool,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
) -> Response {
    let (body, stream_status) = match error {
        ProxyHookError::ModifyResponse(modified) => {
            let usage = blocked_usage(modified.original_response.as_ref());
            let text = modified.message;
            (blocked(text, Some(modified.model), usage), StatusCode::OK)
        }
        ProxyHookError::RejectedRequest { message, .. } => (
            blocked(message, None, blocked_usage(None)),
            StatusCode::BAD_REQUEST,
        ),
        other @ (ProxyHookError::Http { .. }
        | ProxyHookError::Proxy(_)
        | ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::Other(_)) => {
            let raised = FailureAnswer::from(&hook_exception(other, RaisedAt::Clause));
            return render(&raised, call.id, call.include_call_id);
        }
    };
    if !stream {
        return JsonBody(body).into_response();
    }
    let mut response = streamed(&body, deployment, &call).await;
    *response.status_mut() = stream_status;
    response
}

// the stream branches wrap the one blocked answer in a single-chunk stream the relay frames and ends with [DONE]
async fn streamed(
    body: &BlockedCompletion,
    deployment: &ChatDeployment,
    call: &RouteCall<'_>,
) -> Response {
    let chunk = match serde_json::to_value(body).and_then(serde_json::from_value::<Json>) {
        Ok(chunk) => chunk,
        Err(error) => return internal_failure(&error.to_string(), call.id, call.include_call_id),
    };
    let answer = TextStreamResult {
        body: stream::iter([Ok(chunk)]).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    // the block answers in place of the hooks, so the stream runs no headers hook of its own
    let quiet = RouteCall {
        id: call.id,
        started: call.started,
        include_call_id: call.include_call_id,
        stepped: None,
    };
    streaming::render(answer, deployment, &quiet).await
}

fn blocked(text: String, model: Option<String>, usage: JsonValue) -> BlockedCompletion {
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0_u64, |elapsed| elapsed.as_secs());
    BlockedCompletion {
        id: format!("chatcmpl-{}", Uuid::new_v4()),
        object: "text_completion",
        created,
        model,
        choices: [BlockedChoice {
            finish_reason: None,
            index: 0_u32,
            text,
            logprobs: None,
        }],
        usage,
    }
}

// _blocked_response_usage: the blocked answer's own usage when it has one, else zero, as a pre-call block never reached the model
fn blocked_usage(original: Option<&JsonValue>) -> JsonValue {
    match original.and_then(|response| response.get("usage")) {
        Some(usage @ JsonValue::Object(_)) => usage.clone(),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | None => {
            let zero = JsonValue::from(0_u64);
            JsonValue::Object(
                [
                    (String::from("prompt_tokens"), zero.clone()),
                    (String::from("completion_tokens"), zero.clone()),
                    (String::from("total_tokens"), zero),
                ]
                .into_iter()
                .collect(),
            )
        }
    }
}

use axum::Json;
use axum::http::HeaderMap;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatCompletionAnswer;
use betterlite_openai::chat::deployment::ChatDeployment;
use std::sync::Arc;

use crate::app::inference::chat_stream::guardrail_headers;
use crate::app::inference::success_logging::chat_reply;
use crate::app::inference::success_logging::write_back::{metadata_snapshot, write_back_edits};
use crate::guardrails::callback_caps::errors::ProxyHookError;

use super::blocked::hook_answer;
use super::call_hooks::Hooked;
use super::failure::internal_failure;
use super::headers::success_headers;
use super::{CallContext, PreparedChat, Stepped};

// the JSON answer with the deployment's success headers; a stepped request's body is what post_call_success_hook hands back
pub(super) async fn completion_response(
    answer: ChatCompletionAnswer,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
    prepared: PreparedChat,
) -> Response {
    let mut response_headers = success_headers(
        &answer.upstream_headers,
        deployment,
        call.id,
        answer.upstream_time,
        call.started.elapsed(),
    );
    let Some(stepped) = prepared.stepped else {
        if let Some(bare) = &prepared.stream {
            guardrail_headers(&mut response_headers, &bare.data);
        }
        let json = [(CONTENT_TYPE, HeaderValue::from_static("application/json"))];
        return (response_headers, json, answer.body).into_response();
    };
    let body = match serde_json::from_slice::<JsonValue>(&answer.body) {
        Ok(body) => body,
        Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
    };
    // the call's own result, read before the post-call hook rewrites the body
    let reply = match chat_reply(&answer.body, stepped.hooked.answered_at) {
        Ok(reply) => reply,
        Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
    };
    let Stepped {
        hooked: mut step,
        exit,
        ..
    } = stepped;
    let logging = Arc::clone(&step.logging);
    let post_call = hook_with_write_back(&mut step, body, &mut response_headers);
    match exit.log_around_hook(&logging, reply, post_call).await {
        Ok(answered) => (response_headers, Json(answered)).into_response(),
        Err(error) => hook_answer(error, &prepared.request, call),
    }
}

// the post-call hook, then what it recorded in the request's metadata copied onto the logging state the deferred log reads
async fn hook_with_write_back(
    step: &mut Hooked,
    body: JsonValue,
    headers: &mut HeaderMap,
) -> Result<JsonValue, ProxyHookError> {
    let before = metadata_snapshot(&step.data);
    let answered = step.hooks.answer(&mut step.data, body, headers).await;
    write_back_edits(&step.logging, &before, &step.data);
    answered
}

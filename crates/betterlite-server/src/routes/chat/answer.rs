use axum::Json;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatCompletionAnswer;
use betterlite_openai::chat::deployment::ChatDeployment;

use crate::app::inference::chat_stream::guardrail_headers;

use super::call_hooks::failure::{RaisedAt, exception_response, hook_exception};
use super::failure::internal_failure;
use super::headers::success_headers;
use super::{CallContext, PreparedChat};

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
    let Some(mut step) = prepared.stepped else {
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
    let hooked = step
        .hooks
        .answer(&mut step.data, body, &mut response_headers);
    match hooked.await {
        Ok(answered) => (response_headers, Json(answered)).into_response(),
        Err(error) => {
            let raised = hook_exception(error, RaisedAt::Handler);
            exception_response(&raised, call.id, call.include_in_body)
        }
    }
}

use std::sync::Arc;

use axum::Json;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::text_completion::TextCompletionResult;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json as LogValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::completion_chat_bridge::answer::text_answer_body;
use chrono::{DateTime, FixedOffset};

use crate::app::inference::success_logging::FullReply;
use crate::routes::chat::call_hooks::RouteCall;
use crate::routes::chat::headers::success_headers;

use super::blocked::hook_answer;
use super::error::{FailureAnswer, internal_failure, render};

// the completion's JSON answer; a stepped request's body is what post_call_success_hook hands back, with the headers hook's headers over the route's
pub(super) async fn completion_answer(
    result: TextCompletionResult,
    endpoint: CompletionEndpoint,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
) -> Response {
    let include = call.include_call_id;
    let (upstream, body) = match encoded(&result, endpoint, &call) {
        Ok(encoded) => encoded,
        Err(response) => return *response,
    };
    let elapsed = call.started.elapsed();
    let upstream_time = result.upstream_time;
    let mut headers = success_headers(&upstream, deployment, call.id, upstream_time, elapsed);
    let (Some(mut step), Some(exit)) = (call.stepped, call.exit) else {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        return (headers, body).into_response();
    };
    let value = match serde_json::from_slice::<JsonValue>(&body) {
        Ok(value) => value,
        Err(error) => return internal_failure(&error.to_string(), call.id, include),
    };
    let reply = match own_reply(&body, deployment, step.answered_at) {
        Ok(reply) => reply,
        Err(error) => return internal_failure(&error.to_string(), call.id, include),
    };
    let logging = Arc::clone(&step.logging);
    let post_call = step.post_call(value, &mut headers);
    let refused = match exit.log_around_hook(&logging, reply, post_call).await {
        Ok(answered) => return (headers, Json(answered)).into_response(),
        Err(refused) => refused,
    };
    let unhooked = RouteCall {
        id: call.id,
        started: call.started,
        include_call_id: include,
        stepped: None,
        exit: None,
    };
    Box::pin(hook_answer(refused, false, deployment, unhooked)).await
}

// the call's own TextCompletionResponse, read before the post-call hook rewrites the body; the router would stamp the picked deployment on it
fn own_reply(
    body: &[u8],
    deployment: &ChatDeployment,
    answered_at: DateTime<FixedOffset>,
) -> Result<FullReply, serde_json::Error> {
    let mut logged: JsonObject = serde_json::from_slice(body)?;
    let model_id = LogValue::Text(deployment.model_id.clone());
    let mut hidden = JsonObject::from([("model_id".to_owned(), model_id)]);
    if !deployment.api_base.is_empty() {
        let api_base = LogValue::Text(deployment.api_base.clone());
        hidden.insert("api_base".to_owned(), api_base);
    }
    logged.insert("_hidden_params".to_owned(), LogValue::Object(hidden));
    Ok(FullReply {
        result: SuccessResult::Typed(LogValue::Object(logged)),
        answered_at,
    })
}

// the body as its endpoint writes it; the handler leaves get_custom_headers no provider header, so a text answer has only x-litellm-*
fn encoded(
    result: &TextCompletionResult,
    endpoint: CompletionEndpoint,
    call: &RouteCall<'_>,
) -> Result<(HeaderMap, Vec<u8>), Box<Response>> {
    let include = call.include_call_id;
    match endpoint {
        CompletionEndpoint::Text => match serde_json::to_vec(&result.response) {
            Ok(body) => Ok((HeaderMap::new(), body)),
            Err(error) => Err(Box::new(internal_failure(
                &error.to_string(),
                call.id,
                include,
            ))),
        },
        // a chat answer keeps its provider headers, which the route repeats with llm_provider-
        CompletionEndpoint::Chat => match text_answer_body(&result.response) {
            Ok(body) => Ok((result.upstream_headers.clone(), body)),
            Err(failure) => {
                let answer = FailureAnswer {
                    status: failure.status,
                    error_type: failure.error_type,
                    param: failure.param,
                    message: failure.message,
                };
                Err(Box::new(render(&answer, Some(call.id), include)))
            }
        },
    }
}

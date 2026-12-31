use crate::api::anthropic_messages_routes::restamp::override_model;
use axum::Json;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatCompletionAnswer;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use std::sync::Arc;

use crate::app::inference::chat_stream::guardrail_headers;
use crate::app::inference::success_logging::chat_reply;

use super::Stepped;
use super::failed_call::hook_failed;
use super::failure::internal_failure;
use super::headers::success_headers;
use super::{CallContext, PreparedChat};

mod router_logging;
mod usage;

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
    let Some(mut stepped) = prepared.stepped else {
        if let Some(bare) = &prepared.stream {
            guardrail_headers(&mut response_headers, &bare.data);
        }
        let json = [(CONTENT_TYPE, HeaderValue::from_static("application/json"))];
        return (response_headers, json, answer.body).into_response();
    };
    let body = match serde_json::from_slice::<JsonValue>(&answer.body) {
        Ok(body) => client_body(body, &stepped),
        Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
    };
    // the call's own result, read before the post-call hook rewrites the body
    let reply = match chat_reply(&answer.body, stepped.hooked.answered_at) {
        Ok(reply) => reply,
        Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
    };
    usage::record(&stepped, deployment, &body).await;
    let logging = Arc::clone(&stepped.hooked.logging);
    let post_call = stepped.hooked.post_call(body, &mut response_headers);
    let outcome = stepped
        .exit
        .log_around_hook(&logging, reply, post_call)
        .await;
    match outcome {
        Ok(answered) => (response_headers, Json(answered)).into_response(),
        Err(error) => {
            let failed = hook_failed(error, &stepped, &prepared.request, call, Some(deployment));
            Box::pin(failed).await
        }
    }
}

fn client_body(mut body: JsonValue, step: &Stepped) -> JsonValue {
    if let (Some(sdk), JsonValue::Object(fields)) = (&step.sdk, &mut body) {
        let hidden = fields.remove("_hidden_params").unwrap_or(JsonValue::Null);
        let empty = Object::new();
        let meta = hidden.as_object().unwrap_or(&empty);
        let model = step.client_model.as_deref();
        override_model(fields, meta, &sdk.cache_data, model);
    }
    body
}

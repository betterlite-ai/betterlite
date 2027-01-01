use crate::api::anthropic_messages_routes::errors::blocked::decision_object;
use crate::api::anthropic_messages_routes::restamp::override_model;
use axum::Json;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatCompletionAnswer;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json as LogValue;
use betterlite_openai::chat::deployment::ChatDeployment;
use std::mem;
use std::sync::Arc;

use crate::app::inference::chat_stream::guardrail_headers;
use crate::app::inference::success_logging::{FullReply, chat_reply};

use super::blocked::Asked;
use super::failed_call::hook_failed;
use super::failure::internal_failure;
use super::headers::success_headers;
use super::{CallContext, PreparedChat, Stepped};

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
    if let Some((headers, _)) = &mut stepped.routed {
        response_headers = mem::take(headers);
    }
    let (body, reply) = match parse_reply(&answer.body, &stepped, deployment).await {
        Ok(parsed) => parsed,
        Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
    };
    let logging = Arc::clone(&stepped.hooked.logging);
    let post_call = stepped.hooked.post_call(body, &mut response_headers);
    let logged = stepped.exit.log_around_hook(&logging, reply, post_call);
    match logged.await {
        Ok(sent) => (response_headers, Json(restamp(sent, &stepped))).into_response(),
        Err(error) => {
            let asked = Asked::from(&prepared.request);
            let failed = hook_failed(error, &stepped, asked, call, Some(deployment));
            Box::pin(failed).await
        }
    }
}

// Logging needs the original reply before the post-call hook rewrites the body.
async fn parse_reply(
    bytes: &[u8],
    stepped: &Stepped,
    deployment: &ChatDeployment,
) -> Result<(JsonValue, FullReply), serde_json::Error> {
    let body = serde_json::from_slice(bytes)?;
    let mut reply = chat_reply(bytes, stepped.hooked.answered_at)?;
    if let Some((_, params)) = &stepped.routed
        && params.get("cache_hit") == Some(&JsonValue::Bool(true))
        && let SuccessResult::Chat(LogValue::Object(fields)) = &mut reply.result
    {
        fields.insert(
            "_hidden_params".to_owned(),
            LogValue::Object(decision_object(params)),
        );
    } else {
        usage::record(stepped, deployment, &body).await;
    }
    Ok((body, reply))
}

fn restamp(mut sent: JsonValue, stepped: &Stepped) -> JsonValue {
    if let Some(fields) = sent.as_object_mut()
        && let Some((_, params)) = &stepped.routed
    {
        let model = stepped.client_model.as_deref();
        override_model(fields, params, &stepped.hooked.data, model);
    }
    sent
}

use axum::Json;
use axum::http::HeaderMap;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatCompletionAnswer;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::router_observations::success::RequestFacts;
use std::sync::Arc;

use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::app::inference::chat_stream::guardrail_headers;
use crate::app::inference::success_logging::chat_reply;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::failed_call::hook_failed;
use super::failure::internal_failure;
use super::headers::success_headers;
use super::{CallContext, PreparedChat};

mod router_logging;
mod usage;

// what one answer sends: its headers, the body the call returned, and the deployment whose usage it counts
pub(super) struct Answer<'call> {
    pub(super) headers: HeaderMap,
    pub(super) body: Vec<u8>,
    pub(super) hidden: &'call JsonMap,
    pub(super) facts: RequestFacts<'call>,
    // a deployment the route picked itself, which a failure answer reports its timeout for
    pub(super) deployment: Option<&'call ChatDeployment>,
}

// the JSON answer with the deployment's success headers
pub(super) async fn completion_response(
    answer: ChatCompletionAnswer,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
    prepared: PreparedChat,
) -> Response {
    let headers = success_headers(
        &answer.upstream_headers,
        deployment,
        call.id,
        answer.upstream_time,
        call.started.elapsed(),
    );
    let facts = RequestFacts {
        model_group: Some(&deployment.model_group),
        deployment_name: &deployment.litellm_model,
        deployment_id: Some(&deployment.model_id),
    };
    let sent = Answer {
        headers,
        body: answer.body,
        hidden: &JsonMap::new(),
        facts,
        deployment: Some(deployment),
    };
    Box::pin(answered(sent, call, prepared)).await
}

// a stepped request's body is what post_call_success_hook hands back
pub(super) async fn answered(
    answer: Answer<'_>,
    call: &CallContext<'_>,
    prepared: PreparedChat,
) -> Response {
    let Answer {
        headers: mut response_headers,
        body: raw,
        hidden,
        facts,
        deployment,
    } = answer;
    let Some(mut stepped) = prepared.stepped else {
        if let Some(bare) = &prepared.stream {
            guardrail_headers(&mut response_headers, &bare.data);
        }
        let json = [(CONTENT_TYPE, HeaderValue::from_static("application/json"))];
        return (response_headers, json, raw).into_response();
    };
    let body = match serde_json::from_slice::<JsonValue>(&raw) {
        Ok(body) => body,
        Err(error) => return internal_failure(&error.to_string(), call, deployment),
    };
    // the call's own result, read before the post-call hook rewrites the body
    let reply = match chat_reply(&raw, stepped.hooked.answered_at) {
        Ok(reply) => reply,
        Err(error) => return internal_failure(&error.to_string(), call, deployment),
    };
    usage::record(&stepped, facts, &body).await;
    let logging = Arc::clone(&stepped.hooked.logging);
    let post_call = stepped.hooked.post_call(body, &mut response_headers);
    let outcome = stepped
        .exit
        .log_around_hook(&logging, reply, post_call)
        .await;
    match outcome {
        Ok(mut answered) => {
            if let Some(fields) = answered.as_object_mut() {
                override_model(
                    fields,
                    hidden,
                    &stepped.hooked.data,
                    stepped.client_model.as_deref(),
                );
            }
            (response_headers, Json(answered)).into_response()
        }
        Err(error) => {
            let failed = hook_failed(error, &stepped, &prepared.request, call, deployment);
            Box::pin(failed).await
        }
    }
}

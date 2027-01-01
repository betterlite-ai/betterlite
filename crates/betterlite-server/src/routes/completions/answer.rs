use std::sync::{Arc, PoisonError};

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
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::CallTimes;
use betterlite_sdk::call_wrapper::state::LoggingHandle;

use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::app::inference::success_logging::FullReply;
use crate::routes::chat::call_hooks::{Hooked, RouteCall};
use crate::routes::chat::headers::success_headers;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

use super::CompletionState;
use super::blocked::hook_answer;
use super::error::{FailureAnswer, internal_failure, render};

// the completion's JSON answer; a stepped request's body is what post_call_success_hook hands back, with the headers hook's headers over the route's
pub(super) async fn completion_answer(
    result: TextCompletionResult,
    endpoint: CompletionEndpoint,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
    state: &CompletionState,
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
    let reply = match Box::pin(own_reply(&body, deployment, &step, &state.state)).await {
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

// the picked deployment's id and base, as the router stamps them, where the hidden params hold none
pub(super) fn deployment_hidden(hidden: &mut JsonObject, deployment: &ChatDeployment) {
    hidden
        .entry("model_id".to_owned())
        .or_insert_with(|| LogValue::Text(deployment.model_id.clone()));
    // a regional deployment resolves its base at call time, so it has none to stamp
    if !deployment.api_base.is_empty() {
        hidden
            .entry("api_base".to_owned())
            .or_insert_with(|| LogValue::Text(deployment.api_base.clone()));
    }
}

// the call's own TextCompletionResponse, read before the post-call hook rewrites the body, with the hidden params the router and the call wrapper stamp on it
async fn own_reply(
    body: &[u8],
    deployment: &ChatDeployment,
    step: &Hooked,
    server: &ServerState,
) -> Result<FullReply, serde_json::Error> {
    let mut logged: LogValue = serde_json::from_slice(body)?;
    if let LogValue::Object(fields) = &mut logged {
        let mut hidden = JsonObject::new();
        deployment_hidden(&mut hidden, deployment);
        fields.insert("_hidden_params".to_owned(), LogValue::Object(hidden));
    }
    let mut request: RequestMap = serde_json::from_value(JsonValue::Object(step.data.clone()))?;
    // the router hands the call the deployment's model_info, and the wrapper prices by its id
    let id = LogValue::Text(deployment.model_id.clone());
    let model_info = JsonObject::from([("id".to_owned(), id)]);
    request.insert("model_info".to_owned(), LogValue::Object(model_info));
    if let Some(metadata) = text_metadata(server) {
        Box::pin(stamp_metadata(&metadata, &mut logged, step, &request)).await;
    }
    Ok(FullReply {
        result: SuccessResult::Typed(logged),
        answered_at: step.answered_at,
    })
}

// update_response_metadata over the logged copy, as the call wrapper runs it once the call answered
async fn stamp_metadata(
    metadata: &AttemptMetadata,
    logged: &mut LogValue,
    step: &Hooked,
    request: &RequestMap,
) {
    let (start, model, call_type) = {
        let state = step.logging.lock().unwrap_or_else(PoisonError::into_inner);
        (
            state.start_time,
            state.model.clone(),
            state.call_type.clone(),
        )
    };
    let handle = LoggingHandle {
        state: Arc::clone(&step.logging),
        correlation: Arc::default(),
        deferred: Arc::default(),
    };
    let update = MetadataUpdate {
        logging: Some(&handle),
        call_type: &call_type,
        model: Some(&model),
        request,
        times: CallTimes {
            start,
            end: step.answered_at,
        },
        answer: None,
    };
    update_answer(metadata, logged, update).await;
}

// the router attempts' metadata step over the chat route's token counter; a server whose chat calls failed to build stamps nothing
fn text_metadata(server: &ServerState) -> Option<AttemptMetadata> {
    let calls = server.chat_calls().ok()?;
    let sections = &server.config.sections;
    Some(AttemptMetadata {
        service: server.cost_service.service.as_ref().ok().map(Arc::clone),
        counter: Arc::new(TokenizerCounter {
            counter: Arc::clone(&calls.counter),
        }),
        detailed_timing: sections.detailed_timing.enabled,
        vertex: sections.vertex_credential_sources.clone(),
        mantle: attempt_mantle(server),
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

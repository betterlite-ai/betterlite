use std::sync::{Arc, PoisonError};

use axum::Json;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::text_completion::TextCompletionResult;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::call_helpers::headers::{AdditionalHeaders, set_provider_response_headers};
use betterlite_models::decisions::Json as LogValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::completion_chat_bridge::answer::text_answer_body;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::CallTimes;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::{DateTime, FixedOffset};

use crate::api::responses_routes::handler::deployment_hidden;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::routes::chat::call_hooks::{Hooked, RouteCall};
use crate::routes::chat::headers::success_headers;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

use super::CompletionState;
use super::blocked::hook_answer;
use super::error::{FailureAnswer, internal_failure, render};

// what the call answered, and the model the client named, which common_request_processing._override_openai_response_model answers over the provider's
pub(super) struct Answered {
    pub(super) result: TextCompletionResult,
    pub(super) alias: Option<String>,
}

// the call's own answer as the wrapper logs it: its body, the provider's model, the hidden params it carried and its provider headers
struct OwnReply<'reply> {
    body: &'reply [u8],
    model: Option<String>,
    hidden: Option<JsonValue>,
    upstream: &'reply HeaderMap,
}

// a stepped answer on its way through post_call_success_hook
struct Hooking<'reply> {
    step: Hooked,
    // a cache hit spent the exit on its own log, ahead of the hook
    exit: Option<SuccessExit>,
    own: OwnReply<'reply>,
    headers: HeaderMap,
}

// update_response_metadata as the call wrapper runs it, with the model it hands the wrapper and the moment the answer came
pub(super) struct Stamped<'call> {
    pub(super) step: &'call Hooked,
    pub(super) deployment: &'call ChatDeployment,
    // None is the model the cache hit recorded on the logging object
    pub(super) model: Option<&'call str>,
    pub(super) end: DateTime<FixedOffset>,
}

// the completion's JSON answer; a stepped request's body is what post_call_success_hook hands back, with the headers hook's headers over the route's
pub(super) async fn completion_answer(
    answered: Answered,
    endpoint: CompletionEndpoint,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
    state: &CompletionState,
) -> Response {
    let Answered { mut result, alias } = answered;
    // the call's hidden params ride on its logged copy, never on the client's body
    let hidden = result.response.extra.remove("_hidden_params");
    let model = result.response.model.clone();
    if let Some(asked) = alias {
        result.response.model = Some(asked);
    }
    let (upstream, body) = match encoded(&result, endpoint, &call) {
        Ok(encoded) => encoded,
        Err(response) => return *response,
    };
    let elapsed = call.started.elapsed();
    let upstream_time = result.upstream_time;
    let mut headers = success_headers(&upstream, deployment, call.id, upstream_time, elapsed);
    let Some(step) = call.stepped else {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        return (headers, body).into_response();
    };
    let own = OwnReply {
        body: &body,
        model,
        hidden,
        upstream: &upstream,
    };
    let unhooked = RouteCall {
        stepped: None,
        exit: None,
        ..call
    };
    let hooking = Hooking {
        step,
        exit: call.exit,
        own,
        headers,
    };
    Box::pin(hooked_answer(hooking, deployment, unhooked, &state.state)).await
}

// the post-call hook over the body, with the call's own reply logged around it; a hit queued its log ahead of the hook
async fn hooked_answer(
    hooking: Hooking<'_>,
    deployment: &ChatDeployment,
    unhooked: RouteCall<'_>,
    server: &ServerState,
) -> Response {
    let Hooking {
        mut step,
        exit,
        own,
        mut headers,
    } = hooking;
    let (id, include) = (unhooked.id, unhooked.include_call_id);
    let value = match serde_json::from_slice::<JsonValue>(own.body) {
        Ok(value) => value,
        Err(error) => return internal_failure(&error.to_string(), id, include),
    };
    let logged = match exit {
        Some(success) => match Box::pin(own_reply(own, deployment, &step, server)).await {
            Ok(reply) => Some((success, reply)),
            Err(error) => return internal_failure(&error.to_string(), id, include),
        },
        None => None,
    };
    let logging = Arc::clone(&step.logging);
    let post_call = step.post_call(value, &mut headers);
    let outcome = match logged {
        Some((success, reply)) => success.log_around_hook(&logging, reply, post_call).await,
        None => post_call.await,
    };
    match outcome {
        Ok(answered) => (headers, Json(answered)).into_response(),
        Err(refused) => Box::pin(hook_answer(refused, false, deployment, unhooked)).await,
    }
}

// the call's own TextCompletionResponse, read before the post-call hook rewrites the body, with the hidden params the router and the call wrapper stamp on it
async fn own_reply(
    own: OwnReply<'_>,
    deployment: &ChatDeployment,
    step: &Hooked,
    server: &ServerState,
) -> Result<FullReply, serde_json::Error> {
    let mut logged: LogValue = serde_json::from_slice(own.body)?;
    let carried = own.hidden.map(serde_json::from_value::<Option<JsonObject>>);
    let mut hidden = carried.transpose()?.flatten().unwrap_or_default();
    provider_hidden(&mut hidden, own.upstream);
    deployment_hidden(&mut hidden, deployment);
    if let LogValue::Object(fields) = &mut logged {
        // the wrapper logs the provider's answer, before the proxy names the client's model on it
        let model = own.model.map_or(LogValue::Null, LogValue::Text);
        fields.insert("model".to_owned(), model);
        fields.insert("_hidden_params".to_owned(), LogValue::Object(hidden));
    }
    let stamped = Stamped {
        step,
        deployment,
        model: Some(deployment.litellm_model.as_str()),
        end: step.answered_at,
    };
    Box::pin(stamp_metadata(server, &mut logged, stamped)).await?;
    Ok(FullReply {
        result: SuccessResult::Typed(logged),
        answered_at: step.answered_at,
    })
}

// the text answer takes the chat answer's hidden params, its raw and projected provider headers among them; a text endpoint repeats none
fn provider_hidden(hidden: &mut JsonObject, upstream: &HeaderMap) {
    if upstream.is_empty() {
        return;
    }
    let raw = flatten_headers(upstream);
    let provider = set_provider_response_headers(&AdditionalHeaders::default(), &raw);
    let pairs = provider.headers.into_iter();
    let headers = pairs
        .map(|(name, value)| (name, LogValue::Text(value)))
        .collect();
    hidden
        .entry("headers".to_owned())
        .or_insert(LogValue::Object(headers));
    let additional = LogValue::Object(provider.additional_headers);
    hidden
        .entry("additional_headers".to_owned())
        .or_insert(additional);
}

// update_response_metadata over the logged copy; a server whose chat calls failed to build stamps nothing
pub(super) async fn stamp_metadata(
    server: &ServerState,
    logged: &mut LogValue,
    stamped: Stamped<'_>,
) -> Result<(), serde_json::Error> {
    let Some(metadata) = text_metadata(server) else {
        return Ok(());
    };
    let step = stamped.step;
    let mut request: RequestMap = serde_json::from_value(JsonValue::Object(step.data.clone()))?;
    // the router hands the call the deployment's model_info, and the wrapper prices by its id
    let id = LogValue::Text(stamped.deployment.model_id.clone());
    let model_info = JsonObject::from([("id".to_owned(), id)]);
    request.insert("model_info".to_owned(), LogValue::Object(model_info));
    let (start, recorded, call_type) = {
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
        model: Some(stamped.model.unwrap_or(recorded.as_str())),
        request: &request,
        times: CallTimes {
            start,
            end: stamped.end,
        },
        answer: None,
    };
    update_answer(&metadata, logged, update).await;
    Ok(())
}

// the router attempts' metadata step over the chat route's token counter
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

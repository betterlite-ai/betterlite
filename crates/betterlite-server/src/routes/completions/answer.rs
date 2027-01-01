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
use crate::app::inference::router_routing::single::ModelName;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::routes::chat::call_hooks::{Hooked, RouteCall};
use crate::routes::chat::headers::success_headers;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

use super::blocked::hook_answer;
use super::error::{FailureAnswer, internal_failure, render};
use super::hidden::{bridged_hidden, deployment_cost, deployment_hidden, text_hidden};
use super::routed::TextStep;

// Only the provider attempt knows the live deployment and the original chat headers.
pub(super) struct OwnReply {
    pub(super) deployment: ChatDeployment,
    pub(super) source: Source,
}

pub(super) enum Source {
    Text,
    Chat(HeaderMap),
    Cache(JsonObject),
}

// update_response_metadata as the call wrapper runs it, with the model it hands the wrapper and the moment the answer came
struct Stamped<'call> {
    step: &'call Hooked,
    deployment: &'call ChatDeployment,
    // None is the model the cache hit recorded on the logging object
    model: Option<&'call str>,
}

// Bare handlers have no pre-call logging state or post-call hook.
pub(super) fn completion_answer(
    mut result: TextCompletionResult,
    alias: Option<String>,
    endpoint: CompletionEndpoint,
    deployment: &ChatDeployment,
    call: &RouteCall<'_>,
) -> Response {
    result.response.extra.remove("_hidden_params");
    if let Some(asked) = alias {
        result.response.model = Some(asked);
    }
    let (upstream, body) = match encoded(&result, endpoint, call) {
        Ok(encoded) => encoded,
        Err(response) => return *response,
    };
    let elapsed = call.started.elapsed();
    let upstream_time = result.upstream_time;
    let mut headers = success_headers(&upstream, deployment, call.id, upstream_time, elapsed);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    (headers, body).into_response()
}

pub(super) async fn finish(
    value: JsonValue,
    mut headers: HeaderMap,
    mut call: RouteCall<'_>,
    model: ModelName<'_>,
    route: &TextStep,
) -> Response {
    let (id, include) = (call.id, call.include_call_id);
    let (Some(mut step), Some(exit)) = (call.stepped.take(), call.exit.take()) else {
        return internal_failure("missing completion hooks", id, include);
    };
    let saved = &route.reply;
    let own = saved.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(answer) = &own
        && let Ok(name) = HeaderValue::from_str(&answer.deployment.litellm_model)
    {
        headers.insert("x-litellm-model-name", name);
    }
    let logged = own_reply(&value, own, &step, &route.state.state, &exit);
    let (reply, cached) = match Box::pin(logged).await {
        Ok(reply) => reply,
        Err(error) => return internal_failure(&error.to_string(), id, include),
    };
    let logging = Arc::clone(&step.logging);
    let post_call = step.post_call(value, &mut headers);
    let outcome = if cached {
        // A cache hit logs before the hook even when guardrails defer provider replies.
        exit.log_full_reply(&logging, reply);
        post_call.await
    } else {
        exit.log_around_hook(&logging, reply, post_call).await
    };
    match outcome {
        Ok(answered) => {
            let final_body = ModelName::apply(Some(model), answered, &step.data);
            (headers, Json(final_body)).into_response()
        }
        Err(refused) => Box::pin(hook_answer(refused, false, None, call)).await,
    }
}

// The hook and the client's model override must not rewrite the provider's logged reply.
async fn own_reply(
    value: &JsonValue,
    own: Option<Box<OwnReply>>,
    step: &Hooked,
    server: &ServerState,
    exit: &SuccessExit,
) -> Result<(FullReply, bool), serde_json::Error> {
    let mut cached = false;
    let mut logged: LogValue = serde_json::from_value(value.clone())?;
    if let Some(answer) = own {
        let deployment = &answer.deployment;
        cached = matches!(answer.source, Source::Cache(_));
        let mut hidden = match answer.source {
            Source::Chat(headers) => bridged_hidden(&headers, deployment, server, &step.data),
            Source::Text => text_hidden(&step.logging, exit, JsonObject::new())?,
            Source::Cache(params) => text_hidden(&step.logging, exit, params)?,
        };
        deployment_hidden(&mut hidden, deployment, server);
        if let LogValue::Object(fields) = &mut logged {
            fields.insert("_hidden_params".to_owned(), LogValue::Object(hidden));
        }
        let stamped = Stamped {
            step,
            deployment,
            model: (!cached).then_some(deployment.litellm_model.as_str()),
        };
        Box::pin(stamp_metadata(server, &mut logged, stamped)).await?;
    }
    let reply = FullReply {
        result: SuccessResult::Typed(logged),
        answered_at: step.answered_at,
    };
    Ok((reply, cached))
}

// update_response_metadata over the logged copy; a server whose chat calls failed to build stamps nothing
async fn stamp_metadata(
    server: &ServerState,
    logged: &mut LogValue,
    stamped: Stamped<'_>,
) -> Result<(), serde_json::Error> {
    let step = stamped.step;
    let (start, recorded, call_type) = {
        let log = step.logging.lock().unwrap_or_else(PoisonError::into_inner);
        (log.start_time, log.model.clone(), log.call_type.clone())
    };
    let times = CallTimes {
        start,
        end: step.answered_at,
    };
    let pricing = deployment_cost(server, logged, stamped.deployment, &step.data, times);
    Box::pin(pricing).await;
    let Some(metadata) = text_metadata(server) else {
        return Ok(());
    };
    let mut request: RequestMap = serde_json::from_value(JsonValue::Object(step.data.clone()))?;
    // the router hands the call the deployment's model_info, and the wrapper prices by its id
    let id = LogValue::Text(stamped.deployment.model_id.clone());
    let model_info = JsonObject::from([("id".to_owned(), id)]);
    request.insert("model_info".to_owned(), LogValue::Object(model_info));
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
        times,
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

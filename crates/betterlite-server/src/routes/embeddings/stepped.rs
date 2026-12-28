use std::mem;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::http::{HeaderMap, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::error::ModelBlockedError;
use betterlite_core::operation::embedding::{EmbeddingResult, EmbeddingRoute, route_error};
use betterlite_core::routes::CallType;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::provider_error::ProviderFailure;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::provider::Provider;
use betterlite_redact::secret::Redactor;

use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, handle_llm_api_exception,
};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::failure_logging::route_exit;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::success_logging::SuccessExit;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::routes::chat::call_hooks::failure::{
    RaisedAt, exception, exception_response, hook_exception,
};
use crate::routes::chat::call_hooks::{Hooked, RouteCall, RouteHooks};
use crate::routes::chat::headers::success_headers;
use crate::routes::chat::provider_fields::provider_body;
use crate::state::ServerState;

use super::cached::{Logged, Served, embedding_attempt};
use super::failed::{pre_call_failed, step_failure};
use super::read_through::RouteError;
use super::{
    EmbeddingState, StepParts, execute, internal_message, parse_request, read_through, render,
};

pub(super) struct StepRequest<'req> {
    pub(super) server: Arc<ServerState>,
    pub(super) parts: &'req Parts,
    pub(super) path_model: Option<String>,
    pub(super) data: JsonMap,
    pub(super) started: Instant,
}

pub(super) async fn stepped_embedding(
    state: &EmbeddingState,
    request: StepRequest<'_>,
    caller: &IntakeCaller,
) -> Response {
    let server = &request.server;
    let include = server
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let hooks = match RouteHooks::new(server, caller, CallType::Aembedding) {
        Ok(hooks) => hooks,
        Err(error) => return exception_response(&exception(error.to_string(), 500), None, include),
    };
    let step = state
        .step
        .get_or_init(|| async { pre_call_step(server) })
        .await;
    let input = PreCallInput {
        data: request.data.clone(),
        request: request.parts,
        key: &hooks.key,
        route_type: RouteType::Embedding,
        version: None,
        model: request.path_model.as_deref(),
        skip_guardrails: false,
    };
    let outcome = step.pre_call(input).await;
    match outcome {
        Ok(output) => Box::pin(routed_embedding(state, request, hooks, output, caller)).await,
        Err(error) => Box::pin(pre_call_failed(state, error, &hooks.key, server)).await,
    }
}

async fn routed_embedding(
    state: &EmbeddingState,
    request: StepRequest<'_>,
    hooks: RouteHooks,
    output: PreCallOutput,
    caller: &IntakeCaller,
) -> Response {
    let (call_id, hooked) = hooks.attach(output);
    let redactor = &state.executor.redactor;
    let fields = provider_body(&request.data, &hooked.data, ["mock_delay", "mock_timeout"]);
    let encoded = match serde_json::to_vec(&fields) {
        Ok(encoded) => encoded,
        Err(error) => return internal_message(&error.to_string(), &call_id, None, redactor),
    };
    let parsed = match parse_request(&encoded) {
        Ok(parsed) => parsed,
        Err(error) => return render(route_error(&error, redactor), &call_id, None, None),
    };
    let model = hooked.data.get("model").and_then(JsonValue::as_str);
    let mut bound = state.clone();
    let deployment = match read_through::route(&mut bound, model, caller, Some(&hooked)).await {
        Ok(deployment) => deployment,
        Err(error) => {
            let step = Some((request.server.as_ref(), hooked));
            return Box::pin(refused(state, step, error, &call_id)).await;
        }
    };
    let selected = dispatch_selected(&bound, request, (call_id, hooked), parsed, &deployment);
    Box::pin(selected).await
}

async fn dispatch_selected(
    state: &EmbeddingState,
    request: StepRequest<'_>,
    (call_id, hooked): (String, Hooked),
    parsed: EmbeddingRequest,
    deployment: &ChatDeployment,
) -> Response {
    let config = &request.server.config.sections.error_body_call_id;
    let redactor = &state.executor.redactor;
    let logging = Some(&hooked.logging);
    let exit = match SuccessExit::for_step(&request.server, logging, false).await {
        Ok(exit) => exit,
        Err(error) => return internal_message(&error.to_string(), &call_id, None, redactor),
    };
    let failure = match step_failure(state, &request.server).await {
        Ok(failure) => Some(failure),
        Err(error) => return internal_message(&error.to_string(), &call_id, None, redactor),
    };
    let attempt = embedding_attempt(state, &request.server, deployment, &hooked.data).await;
    let call = RouteCall {
        id: &call_id,
        started: request.started,
        include_call_id: config.include_call_id_in_error_body,
        stepped: Some(hooked),
        exit,
    };
    let parts = StepParts { attempt, failure };
    execute(state, parsed, deployment, call, parts).await
}

pub(super) async fn refused(
    state: &EmbeddingState,
    step: Option<(&ServerState, Hooked)>,
    error: RouteError,
    call_id: &str,
) -> Response {
    let message = state
        .executor
        .redactor
        .redact_internal_details(&error.to_string());
    let status = match error {
        RouteError::Missing(_) => return not_found_response(message, call_id),
        RouteError::Decode(_) => {
            return render(EmbeddingRoute::internal(message), call_id, None, None);
        }
        RouteError::Blocked(_) => ModelBlockedError::STATUS.as_u16(),
        RouteError::Reserved(_) => 400,
    };
    let Some((server, hooked)) = step else {
        return exception_response(&exception(message, status), Some(call_id), false);
    };
    let raised = Raised {
        status: Some(status),
        message,
    };
    selection_failed(state, server, hooked, call_id, raised).await
}

fn not_found_response(message: String, call_id: &str) -> Response {
    let route = EmbeddingRoute {
        failure: ProviderFailure {
            status: ProxyModelNotFoundError::STATUS.as_u16(),
            error_type: String::from("invalid_request_error"),
            param: None,
        },
        message: message.clone(),
        upstream_headers: None,
    };
    render(route, call_id, None, Some(message))
}

async fn selection_failed(
    state: &EmbeddingState,
    server: &ServerState,
    hooked: Hooked,
    id: &str,
    refusal: Raised,
) -> Response {
    let config = &server.config.sections;
    let include = config.error_body_call_id.include_call_id_in_error_body;
    let exit = match route_exit(&state.failure, server).await {
        Ok(exit) => exit,
        Err(error) => {
            return exception_response(&exception(error.to_string(), 500), Some(id), include);
        }
    };
    let call = FailureCall {
        key: &hooked.hooks.key,
        data: hooked.data,
        call_id: Some(id),
        model_id: None,
        version: None,
        redactor: &state.executor.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: config.detailed_timing,
        logging: Some(exit.logging(&hooked.logging)),
    };
    let failure = LlmApiFailure::from(refusal);
    match Box::pin(handle_llm_api_exception(failure, call, &exit.proxy_logging)).await {
        LlmApiAnswer::Proxy(raised) => exception_response(&raised, Some(id), include),
        LlmApiAnswer::Status(answer) => answer.into_response(),
    }
}

fn answer_headers(
    result: &mut EmbeddingResult,
    requested: Option<String>,
    deployment: &ChatDeployment,
    call: &RouteCall<'_>,
) -> HeaderMap {
    // The client sees the model it requested, including for a cache hit.
    if let Some(model) = requested {
        result.response.model = model;
    }
    let elapsed = call.started.elapsed();
    let foundry = Provider::slug(deployment) == "azure_ai";
    let projected = foundry.then(|| mem::take(&mut result.upstream_headers));
    let upstream = &result.upstream_headers;
    let mut headers = success_headers(upstream, deployment, call.id, result.upstream_time, elapsed);
    headers.extend(projected.unwrap_or_default());
    headers
}

pub(super) async fn answered(
    served: Served,
    requested: Option<String>,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
    redactor: &Redactor,
) -> Response {
    let mut result = served.answer;
    let mut headers = answer_headers(&mut result, requested, deployment, &call);
    let (Some(mut step), Some(exit)) = (call.stepped, call.exit) else {
        return (headers, Json(result.response)).into_response();
    };
    let body = match serde_json::to_value(&result.response) {
        Ok(body) => body,
        Err(error) => return internal_message(&error.to_string(), call.id, None, redactor),
    };
    let hit = matches!(served.logged, Logged::CacheHit);
    let reply = match served.logged.reply(&body, step.answered_at) {
        Ok(reply) => reply,
        Err(error) => return internal_message(&error.to_string(), call.id, None, redactor),
    };
    let logging = Arc::clone(&step.logging);
    let post_call = step.post_call(body, &mut headers);
    let outcome = if hit {
        // the hit's log is queued at once, ahead of the post-call hook, so a deferring guardrail never holds it
        exit.log_full_reply(&logging, reply);
        post_call.await
    } else {
        exit.log_around_hook(&logging, reply, post_call).await
    };
    match outcome {
        Ok(hooked) => (headers, Json(hooked)).into_response(),
        Err(error) => {
            let raised = hook_exception(error, RaisedAt::Handler);
            exception_response(&raised, Some(call.id), call.include_call_id)
        }
    }
}

use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::embedding::{EmbeddingResult, route_error};
use betterlite_core::routes::CallType;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;

use crate::api::request_intake::IntakeCaller;
use crate::app::inference::pre_call::pre_call_step;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCallInput, PreCallOutput};
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::routes::chat::call_hooks::failure::{
    clause_exception, exception_response, hook_exception, pre_call_response,
};
use crate::routes::chat::call_hooks::{Hooked, RouteCall, RouteHooks, provider_body};
use crate::routes::chat::headers::success_headers;
use crate::routing::router_weights::strip_untrusted_root_controls;
use crate::state::ServerState;

use super::{EmbeddingState, execute, internal_message, read_through, render};

pub(super) struct StepRequest<'req> {
    pub(super) server: Arc<ServerState>,
    pub(super) parts: &'req Parts,
    pub(super) path_model: Option<String>,
    pub(super) data: JsonMap,
    pub(super) started: Instant,
}

// embeddings' base_process_llm_request: B8801's pre-call step first, under the header's call id until the step resolves its own
pub(super) async fn stepped_embedding(
    state: &EmbeddingState,
    request: StepRequest<'_>,
    caller: &IntakeCaller,
    call_id: &str,
) -> Response {
    let server = &request.server;
    let include = server
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let redactor = &state.executor.redactor;
    let hooks = match RouteHooks::new(server, caller, CallType::Aembedding) {
        Ok(hooks) => hooks,
        Err(error) => return internal_message(&error.to_string(), call_id, None, redactor),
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
        Err(error) => pre_call_response(error, call_id, include, embedding_step_exception),
    }
}

// the typed request read from the step's data, so hook edits reach the provider, routed on the model the step hands back
async fn routed_embedding(
    state: &EmbeddingState,
    request: StepRequest<'_>,
    hooks: RouteHooks,
    output: PreCallOutput,
    caller: &IntakeCaller,
) -> Response {
    let config = &request.server.config.sections.error_body_call_id;
    let call_id = output.logging.litellm_call_id.clone();
    let redactor = &state.executor.redactor;
    let encoded = match serde_json::to_vec(&provider_body(&request.data, &output.data)) {
        Ok(encoded) => encoded,
        Err(error) => return internal_message(&error.to_string(), &call_id, None, redactor),
    };
    let mut parsed = match EmbeddingRequest::parse(&encoded) {
        Ok(parsed) => parsed,
        Err(error) => return render(route_error(&error, redactor), &call_id, None, None),
    };
    strip_untrusted_root_controls(&mut parsed.passthrough);
    let model = output.data.get("model").and_then(JsonValue::as_str);
    let deployment = match read_through::route(state, model, caller).await {
        Ok(deployment) => deployment,
        Err(not_found) => return read_through::not_found_response(not_found, &call_id),
    };
    let call = RouteCall {
        id: &call_id,
        started: request.started,
        include_call_id: config.include_call_id_in_error_body,
        stepped: Some(Hooked {
            hooks,
            data: output.data,
        }),
    };
    execute(state, parsed, &deployment, call).await
}

// the embedding answer under the model the client named; a stepped request's body is what post_call_success_hook hands back
pub(super) async fn answered(
    mut result: EmbeddingResult,
    requested: Option<String>,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
    redactor: &Redactor,
) -> Response {
    // common_request_processing._override_openai_response_model answers the model the client named, whichever path answered
    if let Some(model) = requested {
        result.response.model = model;
    }
    let elapsed = call.started.elapsed();
    let upstream = &result.upstream_headers;
    let mut headers = success_headers(upstream, deployment, call.id, result.upstream_time, elapsed);
    let Some(mut step) = call.stepped else {
        return (headers, Json(result.response)).into_response();
    };
    let body = match serde_json::to_value(&result.response) {
        Ok(body) => body,
        Err(error) => return internal_message(&error.to_string(), call.id, None, redactor),
    };
    match step.hooks.answer(&mut step.data, body, &mut headers).await {
        Ok(hooked) => (headers, Json(hooked)).into_response(),
        Err(error) => exception_response(
            &embedding_hook_exception(error),
            call.id,
            call.include_call_id,
        ),
    }
}

// the embeddings except clause: a ProxyException goes out as raised, an HTTPException as ProxyException(str(e), "None", "None", status) under the call id header alone
pub(super) fn embedding_step_exception(failure: PreCallFailure) -> ProxyException {
    match failure {
        PreCallFailure::Proxy(exception) => *exception,
        PreCallFailure::RateLimited(limited) => {
            let mut raised = rate_limited_exception(&limited);
            raised.headers.clear();
            raised
        }
        PreCallFailure::Http { status, detail } => clause_exception(status, &detail),
    }
}

pub(super) fn embedding_hook_exception(error: ProxyHookError) -> ProxyException {
    match error {
        ProxyHookError::Http { status, detail } => {
            clause_exception(status, &JsonValue::String(detail))
        }
        raised @ (ProxyHookError::Proxy(_)
        | ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_)) => hook_exception(raised),
    }
}

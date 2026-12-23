use std::time::Instant;

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_request::CompletionRequest;

use crate::api::request_intake::IntakeCaller;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCallInput, PreCallOutput};
use crate::routes::chat::call_hooks::failure::{exception, exception_response};
use crate::routes::chat::call_hooks::{RouteCall, RouteHooks, provider_body};

use super::error::{internal_failure, pre_call_failure, render, request_failure};
use super::{CompletionState, execute, read_through};

pub(super) struct StepRequest<'req> {
    pub(super) parts: &'req Parts,
    pub(super) path_model: Option<String>,
    pub(super) data: JsonMap,
    pub(super) started: Instant,
}

// proxy_server.py's completion: B8801's pre-call step first, under the header's call id until the step resolves its own
pub(super) async fn stepped_completion(
    state: &CompletionState,
    request: StepRequest<'_>,
    caller: &IntakeCaller,
) -> Response {
    let include = state.include_call_id;
    let hooks = match RouteHooks::new(&state.state, caller, CallType::AtextCompletion) {
        Ok(hooks) => hooks,
        Err(error) => return exception_response(&exception(error.to_string(), 500), None, include),
    };
    let input = PreCallInput {
        data: request.data.clone(),
        request: request.parts,
        key: &hooks.key,
        route_type: RouteType::TextCompletion,
        version: None,
        model: request.path_model.as_deref(),
        skip_guardrails: false,
    };
    let outcome = state.step.pre_call(input).await;
    match outcome {
        Ok(output) => Box::pin(routed_completion(state, request, hooks, output, caller)).await,
        Err(error) => pre_call_failure(error, include),
    }
}

// the typed request read from the step's data, so hook edits reach the provider, routed on the model the step hands back
async fn routed_completion(
    state: &CompletionState,
    request: StepRequest<'_>,
    hooks: RouteHooks,
    output: PreCallOutput,
    caller: &IntakeCaller,
) -> Response {
    let include = state.include_call_id;
    let (call_id, hooked) = hooks.attach(output);
    let encoded = match serde_json::to_vec(&provider_body(&request.data, &hooked.data)) {
        Ok(encoded) => encoded,
        Err(error) => return internal_failure(&error.to_string(), &call_id, include),
    };
    let parsed = match CompletionRequest::parse(&encoded) {
        Ok(parsed) => parsed,
        Err(error) => return request_failure(&error, &encoded, &call_id, include),
    };
    let model = hooked.data.get("model").and_then(JsonValue::as_str);
    let deployment = match read_through::route(&state.state, model, caller).await {
        Ok(deployment) => deployment,
        Err(answer) => return render(&answer, Some(&call_id), include),
    };
    let call = RouteCall {
        id: &call_id,
        started: request.started,
        include_call_id: include,
        stepped: Some(hooked),
    };
    Box::pin(execute(state, parsed, &deployment, call)).await
}

use std::fmt::Display;
use std::sync::Arc;
use std::time::Instant;

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_headers::backend_call::BackendCallArguments;
use betterlite_core::api::request_headers::provider_headers::ProviderHeaders;
use betterlite_core::api::request_intake::input::{RequestIntakeResult, SecretFields};
use betterlite_core::api::request_intake::settings::IntakeEvent;
use betterlite_core::api::request_metadata_safety::metadata::MetadataField;
use betterlite_core::operation::chat::first_message::first_message_has_content;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::anthropic_messages_routes::errors::blocked::decision_object;
use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{FailureCall, LlmApiFailure, handle_llm_api_exception};
use crate::api::request_intake::{IntakeCaller, replay};
use crate::app::inference::chat_stream::DeploymentSlot;
use crate::app::inference::failure_logging::{FailureExit, route_exit};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::prompt_runtime::chat::prepare_prompts;
use crate::app::inference::success_logging::SuccessExit;
use crate::auth::request_body_safety::scan_object;
use crate::messages_call::plan::{MessagesRoute, plan_messages_route, route_input};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::state::ServerState;
use betterlite_core::api::responses_create_call::deps::prompt_status;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

use super::batch::{BatchStep, Batched, batch_chat};
use super::cached::{Cached, cached_chat};
use super::call_hooks::error::HookSetupError;
use super::call_hooks::failure::{exception, exception_response};
use super::call_hooks::{Hooked, RouteHooks};
use super::failed_call::{pre_call_failed, rendered};
use super::failure::internal_failure;
use super::intake::intake_failure;
use super::provider_fields::{REFUSED_KEYS, provider_body};
use super::routed::router_chat;
use super::{CallContext, ChatRouteState, PreparedChat, Stepped, parsed_request};

pub(super) struct StepRequest {
    pub(super) server: Arc<ServerState>,
    pub(super) parts: Parts,
    pub(super) path_model: Option<String>,
    pub(super) data: JsonMap,
}

// chat_completion's base_process_llm_request: B8801's pre-call step, then routing on the model it hands back
pub(super) async fn stepped_chat(
    state: &ChatRouteState,
    request: StepRequest,
    caller: &IntakeCaller,
    started: Instant,
) -> Response {
    let include = state.include_call_id;
    let server = &request.server;
    if let Err(refused) = scan_object(&server.request_body_safety, &decision_object(&request.data))
    {
        return exception_response(&refused, None, include);
    }
    let (hooks, failure) = match route_parts(state, server, caller).await {
        Ok(parts) => parts,
        Err(error) => return exception_response(&exception(error.to_string(), 500), None, include),
    };
    let output = match Box::pin(stepped_pre_call(state, &request, &hooks)).await {
        Ok(output) => output,
        Err(response) => return *response,
    };
    Box::pin(called_chat(
        state,
        request,
        (hooks, failure),
        output,
        started,
    ))
    .await
}

// the rest of base_process_llm_request once the pre-call step ran: the hooks, the batch, the cache and route_request
pub(super) async fn called_chat(
    state: &ChatRouteState,
    request: StepRequest,
    (hooks, failure): (RouteHooks, Arc<FailureExit>),
    mut output: PreCallOutput,
    started: Instant,
) -> Response {
    let prompt = prepare_prompts(&request.server, &mut output).await;
    let (call_id, attached) = hooks.attach(output);
    let mut stepped_call = CallContext {
        id: &call_id,
        include_in_body: state.include_call_id,
        started,
        errors: &state.errors,
    };
    let batch = BatchStep {
        request: &request,
        failure: &failure,
        call: &stepped_call,
    };
    if let Err(error) = prompt {
        return Box::pin(prompt_failed(error, batch, attached)).await;
    }
    let hooked = match Box::pin(batch_chat(batch, attached)).await {
        Batched::Answered(response) => return *response,
        Batched::Passed(kept) => *kept,
    };
    match stepped_prepared(request, hooked, failure, &mut stepped_call) {
        Ok(prepared) => Box::pin(routed_chat(state, prepared, &stepped_call)).await,
        Err(response) => *response,
    }
}

async fn prompt_failed(error: PromptRuntimeError, step: BatchStep<'_>, hooked: Hooked) -> Response {
    let server = &step.request.server;
    let call = FailureCall {
        key: &hooked.hooks.key,
        data: hooked.data,
        call_id: Some(step.call.id),
        model_id: None,
        version: None,
        redactor: &step.call.errors.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: server.config.sections.detailed_timing,
        logging: Some(step.failure.logging(&hooked.logging)),
    };
    let failure = LlmApiFailure::from(Raised {
        status: Some(prompt_status(&error)),
        message: error.to_string(),
    });
    let answer = Box::pin(handle_llm_api_exception(
        failure,
        call,
        &server.shared.proxy_logging,
    ))
    .await;
    rendered(answer, step.call.id, step.call.include_in_body)
}

// B8801's pre-call step over the request's data; a rejection is the answer
async fn stepped_pre_call(
    state: &ChatRouteState,
    request: &StepRequest,
    hooks: &RouteHooks,
) -> Result<PreCallOutput, Box<Response>> {
    let server = &request.server;
    let step = state
        .step
        .get_or_init(|| async { pre_call_step(server) })
        .await;
    let input = PreCallInput {
        data: request.data.clone(),
        request: &request.parts,
        key: &hooks.key,
        route_type: RouteType::Completion,
        version: None,
        model: request.path_model.as_deref(),
        skip_guardrails: false,
    };
    match step.pre_call(input).await {
        Ok(output) => Ok(output),
        Err(error) => Err(Box::new(
            Box::pin(pre_call_failed(state, error, &hooks.key, server)).await,
        )),
    }
}

// the typed request the provider gets, read from the step's data so hook edits reach it
fn stepped_prepared(
    request: StepRequest,
    hooked: Hooked,
    failure: Arc<FailureExit>,
    call: &mut CallContext<'_>,
) -> Result<PreparedChat, Box<Response>> {
    let StepRequest {
        server,
        parts,
        data: client,
        ..
    } = request;
    let internal = |error: &dyn Display, failed: &CallContext<'_>| {
        Box::new(internal_failure(&error.to_string(), failed, None))
    };
    let client_model = client
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    // Let ChatRequest reject unsupported client controls; caching belongs to the response cache step, and a null control is acompletion's default, so both drop as owned kwargs
    let controls = REFUSED_KEYS
        .into_iter()
        .filter(|key| *key != "caching" && client.get(*key).is_some_and(|value| !value.is_null()));
    let mut fields = provider_body(&client, &hooked.data, controls);
    fields.remove("api_version");
    let encoded = serde_json::to_vec(&fields).map_err(|error| internal(&error, call))?;
    let parsed = parsed_request(&encoded, call)?;
    let view = intake_view(&hooked.data).map_err(|error| internal(&error, call))?;
    let mut replayed =
        replay(&view, &parsed).map_err(|rejected| Box::new(intake_failure(&rejected, call)))?;
    // _override_openai_response_model stamps the model the client asked for, not the alias the step routed on
    replayed.model.clone_from(&client_model);
    let exit = SuccessExit::for_server(&server).map_err(|error| internal(&error, call))?;
    Ok(PreparedChat {
        request: replayed,
        has_content: first_message_has_content(&encoded),
        stream: None,
        stepped: Some(Stepped {
            hooked,
            exit,
            failure,
            server,
            parts,
            client_model,
            cache: None,
            routed: None,
        }),
    })
}

// replay and the edge overrides read an intake result; the step's data carries what they read
pub(super) fn intake_view(data: &JsonMap) -> Result<RequestIntakeResult, serde_json::Error> {
    let organization = data.get("organization").and_then(JsonValue::as_str);
    let backend = BackendCallArguments {
        headers: None,
        organization: organization.map(str::to_owned),
        timeout: data.get("timeout").and_then(JsonValue::as_f64),
        stream_timeout: None,
        client_side_timeout: false,
        num_retries: None,
        keepalive_seconds: None,
    };
    Ok(RequestIntakeResult {
        data: serde_json::from_value(JsonValue::Object(data.clone()))?,
        metadata_variable_name: MetadataField::Metadata,
        backend,
        provider: ProviderHeaders::default(),
        user: None,
        internal_user_id: None,
        diagnostics: Vec::new(),
        excluded_policies: Vec::new(),
        event: IntakeEvent {
            service: "pre_call",
            call_type: "acompletion",
            duration_seconds: 0.0_f64,
            start_time: 0.0_f64,
            end_time: 0.0_f64,
            parent_otel_span: None,
        },
        secret_fields: SecretFields::default(),
    })
}

// the client decorator reads the cache before route_request and answers a hit without it; the key is built on the group's first startup row
async fn routed_chat(
    state: &ChatRouteState,
    prepared: PreparedChat,
    call: &CallContext<'_>,
) -> Response {
    let data = prepared.stepped.as_ref().map(|step| &step.hooked.data);
    let model = data
        .and_then(|fields| fields.get("model"))
        .and_then(JsonValue::as_str);
    // the user_config branch answers from the request's own router and its cache, never the proxy row's
    let own_router = data.is_some_and(|fields| {
        let input = route_input("acompletion", fields, false, None);
        plan_messages_route(&input, None) == MessagesRoute::UserConfig
    });
    let mut rows = state.executor.deployments.iter().enumerate();
    let found = rows.find(|(_, row)| Some(row.model_group.as_str()) == model);
    let Some((index, row)) = found.filter(|_| !own_router) else {
        return Box::pin(router_chat(state, prepared, call)).await;
    };
    let keyed = prepared.routed(DeploymentSlot(index), call.started);
    match Box::pin(cached_chat(state, keyed, row, call)).await {
        Cached::Answered(response) => response,
        Cached::Call(pending) => Box::pin(router_chat(state, *pending, call)).await,
    }
}

// the route's hooks and its failure exit, both ready before a stepped request's pre-call step runs
pub(super) async fn route_parts(
    state: &ChatRouteState,
    server: &Arc<ServerState>,
    caller: &IntakeCaller,
) -> Result<(RouteHooks, Arc<FailureExit>), HookSetupError> {
    let hooks = RouteHooks::new(server, caller, CallType::Acompletion)?;
    let exit = route_exit(&state.failure, server)
        .await
        .map_err(|source| HookSetupError::Failure { source })?;
    Ok((hooks, exit))
}

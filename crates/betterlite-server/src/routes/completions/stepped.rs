use std::sync::Mutex;
use std::time::Instant;

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_core::operation::text_completion::{
    ChatCallAnswer, ChatCallMode, TextCompletionCallInput, TextCompletionFailure,
};
use betterlite_core::routes::CallType;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::completion_chat_bridge::{overrides, reasoning::Capabilities};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_request::CUSTOM_PROMPT_PARAMS;
use betterlite_provider::azure_dispatch;
use betterlite_provider::hosted_platform_dispatch::gateway::HostedPlatform;
use betterlite_provider::operation::{ChatOperation, OperationRequest};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use indexmap::IndexMap;

use crate::api::request_intake::IntakeCaller;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::routes::chat::call_hooks::failure::{exception, exception_response};
use crate::routes::chat::call_hooks::{RouteCall, RouteHooks};
use crate::routes::chat::provider_fields::provider_body;
use crate::server::chat_setup::provider_call::{chat_error, posted_error};

use super::bridge::{MISMATCHED, chat_bridge};
use super::cached::cached_call;
use super::error::{chat_call_failure, chat_reply, internal_failure, render, request_failure};
use super::failed::pre_call_failed;
use super::options::{chat_input, parse_input};
use super::{CompletionCalls, CompletionEndpoint, CompletionState, read_through};

const TEXT_CONTROLS: &str = "timeout max_retries base_model provider_specific_header \
    provider_affinity_header session_id litellm_session_id metadata litellm_metadata";

pub(super) struct StepRequest<'req> {
    pub(super) parts: &'req Parts,
    pub(super) path_model: Option<String>,
    pub(super) data: JsonMap,
    pub(super) started: Instant,
}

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
        Err(error) => {
            let path = request.parts.uri.path();
            Box::pin(pre_call_failed(state, error, &hooks.key, path)).await
        }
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
    let model = hooked.data.get("model").and_then(JsonValue::as_str);
    let deployment = match read_through::route(&state.state, model, caller).await {
        Ok(deployment) => deployment,
        Err(answer) => return render(&answer, Some(&call_id), include),
    };
    // the callbacks keep the request data, and the cache and the provider read it with the defaults merged
    let kwargs = with_text_defaults(hooked.data.clone(), &deployment);
    let controls = CUSTOM_PROMPT_PARAMS
        .into_iter()
        .chain(TEXT_CONTROLS.split_whitespace());
    let mut fields = provider_body(&request.data, &kwargs, controls);
    // The request overrides the deployment default, but the global flag always enables dropping.
    let call_drop = match fields.get("drop_params") {
        None | Some(JsonValue::Null) => deployment.drop_policy.drop_params.unwrap_or(false),
        Some(JsonValue::Bool(flag)) => *flag,
        Some(_other) => {
            let error = exception(String::from("drop_params must be a boolean"), 400);
            return exception_response(&error, Some(&call_id), include);
        }
    };
    let drop_params = deployment.global_drop_params || call_drop;
    // Intake controls travel with the request but are outside the text endpoint's parameter list.
    let intake = ["ttl", "drop_params"].map(|key| fields.remove_entry(key));
    let encoded = match serde_json::to_vec(&fields) {
        Ok(encoded) => encoded,
        Err(error) => return internal_failure(&error.to_string(), &call_id, include),
    };
    let mut parsed = match parse_input(&encoded, drop_params) {
        Ok(parsed) => parsed,
        Err(error) => return request_failure(&error, &encoded, &call_id, include),
    };
    parsed.passthrough.extend(intake.into_iter().flatten());
    let call = RouteCall {
        id: &call_id,
        started: request.started,
        include_call_id: include,
        stepped: Some(hooked),
        exit: None,
    };
    Box::pin(cached_call(state, parsed, &deployment, call, &kwargs)).await
}

fn with_text_defaults(data: JsonMap, deployment: &ChatDeployment) -> JsonMap {
    let mut kwargs: IndexMap<_, _> = data.into_iter().collect();
    let provider = Provider::slug(deployment);
    deployment.request_params.text.fill(&mut kwargs, provider);
    kwargs.into_iter().collect()
}

pub(super) fn fill(
    kwargs: &mut IndexMap<String, JsonValue>,
    deployment: &ChatDeployment,
    endpoint: CompletionEndpoint,
) {
    let provider = Provider::slug(deployment);
    deployment.request_params.text.fill(kwargs, provider);
    if endpoint == CompletionEndpoint::Chat {
        // Guided decoding builds a body before chat defaults run, so start with the router's effective body.
        if kwargs.get("extra_body").is_none_or(JsonValue::is_null)
            && let Some(extra) = &deployment.request_params.extra_body
            && let Ok(value) = serde_json::to_value(extra)
        {
            kwargs.insert(String::from("extra_body"), value);
        }
        let direct = kwargs
            .shift_remove("base_model")
            .filter(JsonValue::is_string);
        overrides::stage_openai(
            kwargs,
            provider,
            &deployment.drop_policy.additional_drop_params,
        );
        if (provider == "azure" || HostedPlatform::from_slug(provider).is_some())
            && let Some(base) = direct.or_else(|| match &deployment.base_model {
                Some(Json::Text(name)) => Some(JsonValue::from(name.clone())),
                Some(_) | None => kwargs.get("model_info")?.get("base_model").cloned(),
            })
        {
            kwargs.insert(String::from("base_model"), base);
        }
    }
}

pub(super) async fn chat(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    mode: ChatCallMode,
) -> Result<ChatCallAnswer, TextCompletionFailure> {
    let executor = &calls.state.executor;
    let id = &call.deployment.model_id;
    let stream = matches!(mode, ChatCallMode::Streamed);
    let fields = &call.request.passthrough;
    let slug = Provider::slug(&call.deployment);
    let openai = slug == "openai"
        && (fields.contains_key(overrides::OPENAI_OVERRIDES) || call.request.logprobs.is_some());
    if (!openai && slug != "azure") || (!stream && executor.mock.responses.contains_key(id)) {
        return Box::pin(chat_bridge(calls, call, mode)).await;
    }
    let azure = &calls.state.azure_runtime.composition;
    let provider = Provider::from_deployment(&call.deployment, azure)
        .map_err(|error| chat_call_failure(chat_error(error), calls, &call.deployment))?;
    let mut deployment = Deployment::from_chat(&call.deployment);
    if !stream {
        deployment.regional = calls.state.regional_runtime.runtime.as_ref().ok().cloned();
    }
    let content = &calls.state.config.sections.openai_chat_content;
    deployment.openai_system_messages_first = content.openai_system_messages_first;
    let prepared = prepare(calls, call, &mode, &provider, &deployment).await?;
    let pool = &executor.client;
    let client = pool.deployments.get(id).unwrap_or(pool);
    let started = Instant::now();
    let posted = |error| {
        let failure = posted_error(&prepared, error, call.logging);
        chat_call_failure(failure, calls, &call.deployment)
    };
    let upstream = provider
        .execute(client, &prepared, &deployment)
        .await
        .map_err(posted)?;
    let headers = upstream.headers().clone();
    let result = provider.decode(&prepared, upstream).map_err(posted)?;
    chat_reply(calls, call, result, headers, started.elapsed()).await
}

async fn prepare(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    mode: &ChatCallMode,
    provider: &Provider,
    deployment: &Deployment,
) -> Result<PreparedRequest, TextCompletionFailure> {
    let executor = &calls.state.executor;
    let failure = |error| chat_call_failure(chat_error(error), calls, &call.deployment);
    let chat = Box::new(ChatOperation {
        model: deployment.model.clone(),
        request: merged_request(&call.deployment, &chat_input(call.request)?),
        control: ControlOptions::default(),
    });
    if let Provider::Azure(adapter) = provider {
        let stream = matches!(mode, ChatCallMode::Streamed);
        let live = executor.model_cost.load();
        let flags = Capabilities {
            catalog: &live.catalog,
            source: Some(&live.cost_map),
            index: calls.azure_keys.get(&live, |_, _| Mutex::default()),
        };
        let input =
            azure_dispatch::chat_call(&chat, deployment, stream, Some(flags)).map_err(failure)?;
        let composition = adapter.call_composition(&input).await.map_err(failure)?;
        return azure_dispatch::prepared(&composition, input).map_err(failure);
    }
    let operation = openai_operation(call, mode, chat);
    let mut prepared = provider
        .prepare(&operation, deployment, &executor.catalog)
        .map_err(failure)?;
    let extra = call.request.passthrough.get(overrides::OPENAI_OVERRIDES);
    merge_openai(&mut prepared, extra.unwrap_or(&JsonValue::Null), call)?;
    Ok(prepared)
}

fn openai_operation(
    call: &TextCompletionCallInput<'_>,
    mode: &ChatCallMode,
    mut chat: Box<ChatOperation>,
) -> OperationRequest {
    let request = &mut chat.request;
    if request.passthrough.shift_remove("logprobs").is_some() {
        request.logprobs = Some(true);
    }
    if call.request.stream.is_none() {
        let marker = TEXT_COMPLETION_STREAM_ABSENT.to_owned();
        request.passthrough.insert(marker, JsonValue::Bool(true));
    }
    match mode {
        ChatCallMode::Buffered => OperationRequest::Chat(chat),
        ChatCallMode::Streamed => OperationRequest::Stream(chat),
    }
}

fn merge_openai(
    prepared: &mut PreparedRequest,
    extra: &JsonValue,
    call: &TextCompletionCallInput<'_>,
) -> Result<(), TextCompletionFailure> {
    let (PreparedRequest::Chat(chat) | PreparedRequest::Stream(chat)) = prepared else {
        return Err(TextCompletionFailure::internal(MISMATCHED));
    };
    let invalid = |error: serde_json::Error| TextCompletionFailure::internal(&error.to_string());
    let defaults = &call.deployment.drop_policy.additional_drop_params;
    let paths = overrides::drop_paths(call.request, defaults).map_err(invalid)?;
    let fields = serde_json::from_value(extra.clone()).map_err(invalid)?;
    let nested = [(String::from("extra_body"), fields)].into_iter().collect();
    let mut kept = apply_nested_drop_params(nested, &paths).map_err(|error| {
        TextCompletionFailure::new(400, Some("invalid_request_error"), error.to_string())
    })?;
    let extra_body = kept.remove("extra_body");
    overrides::apply_openai(&mut chat.http.body, call.request.logprobs, extra_body).map_err(invalid)
}

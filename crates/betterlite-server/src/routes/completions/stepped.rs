use std::iter::once;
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
use betterlite_openai::completion_chat_bridge::openai as openai_text;
use betterlite_openai::completion_chat_bridge::overrides;
use betterlite_openai::completion_chat_bridge::reasoning::{Capabilities, Reasoning};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_openai::text_completion_request::CUSTOM_PROMPT_PARAMS;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_provider::hosted_platform_dispatch::gateway::HostedPlatform;
use betterlite_provider::operation::{ChatOperation, OperationError, OperationRequest};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Adapter as _;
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
use crate::utility_routes::metadata::MetadataState;

use self::header_order::encode_fields;
use super::bridge::{MISMATCHED, chat_bridge};
use super::cached::cached_call;
use super::error::{chat_call_failure, chat_reply, internal_failure, render, request_failure};
use super::failed::pre_call_failed;
use super::options::{call_input, parse_input};
use super::{CompletionCalls, CompletionEndpoint, CompletionState, read_through};

const TEXT_CONTROLS: &str = "timeout max_retries base_model provider_specific_header \
    provider_affinity_header session_id litellm_session_id metadata litellm_metadata";

pub(super) struct StepRequest<'req> {
    pub(super) body: &'req [u8],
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
    let mut fields = text_fields(&request.data, &kwargs);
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
    let encoded = match encode_fields(request.body, fields) {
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

fn text_fields(client: &JsonMap, kwargs: &JsonMap) -> JsonMap {
    let controls = CUSTOM_PROMPT_PARAMS
        .into_iter()
        .chain(TEXT_CONTROLS.split_whitespace());
    provider_body(client, kwargs, controls)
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
        if (matches!(provider, "azure" | "openai") || HostedPlatform::from_slug(provider).is_some())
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
    mut call: TextCompletionCallInput<'_>,
    mode: ChatCallMode,
) -> Result<ChatCallAnswer, TextCompletionFailure> {
    // Neither chat path may restore the two deployment defaults excluded by the text bridge.
    call.deployment.request_params.metadata = None;
    call.deployment.request_params.prompt_cache_retention = None;
    let executor = &calls.state.executor;
    let id = &call.deployment.model_id;
    let stream = matches!(mode, ChatCallMode::Streamed);
    let slug = Provider::slug(&call.deployment);
    let live = calls.execution.model_cost.load();
    let sets = calls.execution.catalog.get(&live, CompletionCatalog::grown);
    let openai = slug == "openai"
        && openai_text::uses_model_policy(call.request, &call.deployment.litellm_model, &sets);
    if (!openai && slug != "azure") || (!stream && executor.mock.responses.contains_key(id)) {
        return Box::pin(chat_bridge(calls, &call, mode)).await;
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
    let prepared = prepare(calls, &call, &mode, &provider, &deployment).await?;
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
    chat_reply(calls, &call, result, headers, started.elapsed()).await
}

async fn prepare(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    mode: &ChatCallMode,
    provider: &Provider,
    deployment: &Deployment,
) -> Result<PreparedRequest, TextCompletionFailure> {
    let failure = |error| chat_call_failure(chat_error(error), calls, &call.deployment);
    let input = call_input(calls, call)?;
    let mut chat = Box::new(ChatOperation {
        model: deployment.model.clone(),
        request: merged_request(&call.deployment, &input),
        control: ControlOptions::default(),
    });
    if let Provider::Azure(adapter) = provider {
        let stream = matches!(mode, ChatCallMode::Streamed);
        let live = calls.state.executor.model_cost.load();
        let flags = Capabilities::live(&live, &calls.catalog_keys);
        let prepared = adapter.prepare_chat(&chat, deployment, stream, flags).await;
        return prepared.map_err(failure);
    }
    let invalid = |error: serde_json::Error| TextCompletionFailure::internal(&error.to_string());
    let paths = overrides::drop_paths(call.request, &call.deployment).map_err(invalid)?;
    let extra = overrides::take_openai(&mut chat.request.passthrough, &paths);
    let operation = openai_operation(calls, call, mode, chat, &paths)
        .await
        .map_err(failure)?;
    let mut prepared = provider
        .prepare(&operation, deployment, &calls.state.executor.catalog)
        .map_err(failure)?;
    let (PreparedRequest::Chat(sent) | PreparedRequest::Stream(sent)) = &mut prepared else {
        return Err(TextCompletionFailure::internal(MISMATCHED));
    };
    let fields = serde_json::from_value(extra).map_err(invalid)?;
    let nested = once((String::from("extra_body"), fields)).collect();
    let mut kept = apply_nested_drop_params(nested, &paths).map_err(|error| {
        TextCompletionFailure::new(400, Some("invalid_request_error"), error.to_string())
    })?;
    let body = &mut sent.http.body;
    let kept_body = kept.remove("extra_body");
    overrides::apply_openai(body, call.request.logprobs, kept_body).map_err(invalid)?;
    Ok(prepared)
}

async fn openai_operation(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    mode: &ChatCallMode,
    mut chat: Box<ChatOperation>,
    paths: &[String],
) -> Result<OperationRequest, OperationError> {
    let request = &mut chat.request;
    // prepare rebuilds the request through serde, and the text headers never serialize
    let text = request.text_headers.take();
    let live = calls.execution.model_cost.load();
    let sets = calls.execution.catalog.get(&live, CompletionCatalog::grown);
    let flags = Capabilities::live(&live, &calls.catalog_keys);
    let config = Reasoning::for_model(&chat.model, flags, Some(&sets));
    let metadata = MetadataState::build(&calls.state.config, &live, None);
    let params = ChatParams {
        resolution: &metadata.resolution(),
        cost_map: &metadata.cost_map,
    };
    openai_text::prepare(request, &call.deployment, &config, paths, |hint| {
        params.supported_with_catalog(&chat.model, Some("openai"), hint, &config.catalog)
    })
    .await
    .map_err(|source| OperationError::Parameters { source })?;
    request.text_headers = text;
    if call.request.stream.is_none() {
        let marker = TEXT_COMPLETION_STREAM_ABSENT.to_owned();
        request.passthrough.insert(marker, JsonValue::Bool(true));
    }
    Ok(match mode {
        ChatCallMode::Buffered => OperationRequest::Chat(chat),
        ChatCallMode::Streamed => OperationRequest::Stream(chat),
    })
}

mod header_order;
mod tests;

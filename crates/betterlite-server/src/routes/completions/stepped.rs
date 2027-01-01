use std::iter::once;
use std::time::Instant;

use axum::body::Bytes;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_intake::handoff::TRUSTED_CALLBACK_VARS_FIELD;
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
use betterlite_openai::completion_chat_bridge::reasoning::Capabilities;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_provider::hosted_platform_dispatch::gateway::HostedPlatform;
use betterlite_provider::operation::ChatOperation;
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Adapter as _;
use betterlite_provider::provider::Provider;
use betterlite_sdk::router_call_contract::error::GenericError;
use indexmap::IndexMap;
use opentelemetry::{Context, context::FutureExt as _};

use crate::api::request_intake::IntakeCaller;
use crate::app::inference::router_calls::text_executors::failed;
use crate::app::inference::success_logging::SuccessExit;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::routes::chat::call_hooks::failure::{exception, exception_response};
use crate::routes::chat::call_hooks::{RouteCall, RouteHooks};
use crate::server::chat_setup::provider_call::{chat_error, posted_error};

use self::header_order::encode_fields;
use super::bridge::{MISMATCHED, chat_bridge};
use super::error::{chat_call_failure, chat_reply, internal_failure};
use super::failed::pre_call_failed;
use super::options::{call_input, openai_operation, parse_input};
use super::{CompletionCalls, CompletionEndpoint, CompletionState, routed};

pub(super) struct StepRequest<'req> {
    pub(super) body: &'req Bytes,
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
        Ok(output) => Box::pin(routed_completion(state, request, hooks, output)).await,
        Err(error) => {
            let path = request.parts.uri.path();
            Box::pin(pre_call_failed(state, error, &hooks.key, path)).await
        }
    }
}

struct TextInput {
    body: Bytes,
    controls: JsonMap,
}

// The shared executor filters these text controls out of the provider body.
fn text_controls(data: &JsonMap) -> JsonMap {
    const TEXT_CONTROLS: [&str; 4] = ["timeout", "max_retries", "metadata", "litellm_metadata"];
    let callbacks = data
        .get(TRUSTED_CALLBACK_VARS_FIELD)
        .and_then(JsonValue::as_object);
    TEXT_CONTROLS
        .into_iter()
        .filter(|key| callbacks.is_none_or(|vars| !vars.contains_key(*key)))
        .filter_map(|key| data.get(key).map(|value| (key.to_owned(), value.clone())))
        .collect()
}

async fn routed_completion(
    state: &CompletionState,
    request: StepRequest<'_>,
    hooks: RouteHooks,
    output: PreCallOutput,
) -> Response {
    let include = state.include_call_id;
    let (call_id, hooked) = hooks.attach(output);
    let streamed = matches!(hooked.data.get("stream"), Some(JsonValue::Bool(true)));
    let exit = match SuccessExit::for_step(&state.state, Some(&hooked.logging), streamed).await {
        Ok(exit) => exit,
        Err(error) => return internal_failure(&error.to_string(), &call_id, include),
    };
    let context = Context::current_with_value(TextInput {
        body: request.body.clone(),
        controls: text_controls(&hooked.data),
    });
    let call = RouteCall {
        id: &call_id,
        started: request.started,
        include_call_id: include,
        stepped: Some(hooked),
        exit,
    };
    let future = routed::completion(state, request, call, streamed);
    Box::pin(future.with_context(context)).await
}

pub(super) fn prompt(
    data: JsonMap,
    deployment: &ChatDeployment,
) -> Result<CompletionRequest, GenericError> {
    let mut fields = with_text_defaults(data, deployment);
    // The request overrides the deployment default, but the global flag always enables dropping.
    let call_drop = match fields.get("drop_params") {
        None | Some(JsonValue::Null) => deployment.drop_policy.drop_params.unwrap_or(false),
        Some(JsonValue::Bool(flag)) => *flag,
        Some(_other) => return Err(failed(400, "drop_params must be a boolean")),
    };
    let drop_params = deployment.global_drop_params || call_drop;
    // Intake controls travel with the request but are outside the text endpoint's parameter list.
    let intake = ["ttl", "drop_params"].map(|key| fields.remove_entry(key));
    let context = Context::current();
    let encoded = match context.get::<TextInput>() {
        Some(input) => {
            for (key, value) in &input.controls {
                fields.entry(key.clone()).or_insert_with(|| value.clone());
            }
            encode_fields(&input.body, fields)
        }
        None => serde_json::to_vec(&fields),
    }
    .map_err(|error| failed(500, &error.to_string()))?;
    let mut parsed =
        parse_input(&encoded, drop_params).map_err(|error| failed(400, &error.to_string()))?;
    parsed.passthrough.extend(intake.into_iter().flatten());
    Ok(parsed)
}

pub(super) fn with_text_defaults(data: JsonMap, deployment: &ChatDeployment) -> JsonMap {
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

fn needs_bridge(calls: &CompletionCalls, call: &TextCompletionCallInput<'_>, stream: bool) -> bool {
    let slug = Provider::slug(&call.deployment);
    let live = calls.execution.model_cost.load();
    let sets = calls.execution.catalog.get(&live, CompletionCatalog::grown);
    let openai = slug == "openai"
        && openai_text::uses_model_policy(call.request, &call.deployment.litellm_model, &sets);
    let mocks = &calls.state.executor.mock.responses;
    (!openai && slug != "azure") || (!stream && mocks.contains_key(&call.deployment.model_id))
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
    if needs_bridge(calls, &call, stream) {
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
    let mut chat = Box::new(ChatOperation {
        model: deployment.model.clone(),
        request: merged_request(&call.deployment, &call_input(calls, call)?),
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
    let mut prepared = openai_operation(calls, call, mode, chat, &paths)
        .await
        .and_then(|request| provider.prepare(&request, deployment, &calls.state.executor.catalog))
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
    overrides::apply_openai(body, call.request.logprobs, kept.remove("extra_body"))
        .map_err(invalid)?;
    Ok(prepared)
}

mod header_order;
mod tests;

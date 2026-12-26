use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::control_options::{
    ControlOptions, InvalidControlOption, parse_control_options,
};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::ParameterError;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::chat::deployment::vertex::{VertexChatRequest, VertexEntry};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::chat::{ChatRequest, RequestError, client_mock};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::azure_dispatch::call_environment::PrepareWithSecrets as _;
use betterlite_provider::bedrock_dispatch::gateway::service_failure;
use betterlite_provider::operation::{
    ChatCompletion, ChatOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_provider::vertex_dispatch::{VertexAiRequest, VertexAiResult};
use http::HeaderMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

use super::legacy_providers::{LegacyProviders, handler};

// the runtimes one provider call reaches: the Anthropic gateway and the startup Azure composition
#[derive(Clone, Copy)]
pub(crate) struct Runtimes<'runtime> {
    pub(crate) anthropic: Option<&'runtime Arc<AnthropicRuntime>>,
    pub(crate) regional: Option<&'runtime Arc<RegionalRuntime>>,
    pub(crate) self_hosted: Option<&'runtime Arc<SelfHostedRuntime>>,
    pub(crate) subscription: Option<&'runtime Arc<SubscriptionRuntime>>,
    pub(crate) azure: &'runtime Arc<Composition>,
    // the request's pre-call LoggingState, which an xAI failure posts on; None where no route state reaches the call
    pub(crate) logging: Option<&'runtime Mutex<LoggingState>>,
    // the custom_provider_map handlers and the legacy settings, None where a caller has no Shared
    pub(crate) legacy: Option<&'runtime Arc<LegacyProviders>>,
    // litellm.openai_system_messages_first as this call reads it; an embedding has no messages to reorder
    pub(crate) system_messages_first: bool,
}

impl Runtimes<'_> {
    // the deployment's inputs with every runtime the call reaches
    #[must_use]
    pub(crate) fn inputs(self, deployment: &ChatDeployment) -> Deployment {
        let mut inputs = Deployment::from_chat(deployment);
        inputs.anthropic = self.anthropic.cloned();
        inputs.regional = self.regional.cloned();
        inputs.self_hosted = self.self_hosted.cloned();
        inputs.subscription = self.subscription.cloned();
        inputs.legacy = self.legacy.and_then(|all| all.inputs(deployment));
        inputs.openai_system_messages_first = self.system_messages_first;
        inputs
    }
}

pub(crate) fn control_options(
    request: &ChatRequest,
) -> Result<ControlOptions, InvalidControlOption> {
    let Some(given) = request.passthrough.get("stream_chunk_size") else {
        return ControlOptions::new(None);
    };
    let value: JsonValue = serde_json::from_value(given.clone())
        .map_err(|_error| InvalidControlOption::StreamChunkSize)?;
    parse_control_options(Some(&value))
}

pub(crate) async fn answer_chat(
    executor: &ChatExecutor,
    request: &ChatRequest,
    deployment: &ChatDeployment,
    control: ControlOptions,
    runtimes: Runtimes<'_>,
) -> Result<(OperationResult, HeaderMap, Duration), CallError<ChatError>> {
    if !chat_mocks_resolve(executor, deployment, request)? {
        return provider_chat(executor, request, deployment, control, runtimes).await;
    }
    let outcome = executor.send(deployment, request).await?;
    Ok((
        OperationResult::Chat(ChatCompletion::OpenAi(Box::new(outcome.response))),
        outcome.upstream.headers,
        outcome.upstream_time,
    ))
}

fn chat_mocks_resolve(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &ChatRequest,
) -> Result<bool, ChatError> {
    let (client_response, client_tool_calls) =
        client_mock(&request.passthrough, executor.mock.permission)
            .map_err(|source| ChatError::from(RequestError::Body { source }))?;
    let resolved = resolve_mock(
        executor.mock.responses.get(&deployment.model_id),
        client_response.as_ref(),
        client_tool_calls.as_deref(),
        request.choice_count,
    );
    Ok(resolved.is_some())
}

async fn provider_chat(
    executor: &ChatExecutor,
    request: &ChatRequest,
    deployment: &ChatDeployment,
    control: ControlOptions,
    runtimes: Runtimes<'_>,
) -> Result<(OperationResult, HeaderMap, Duration), CallError<ChatError>> {
    let provider = match Provider::from_deployment(deployment, runtimes.azure) {
        Ok(provider) => provider,
        Err(missing) => return handler::chat(runtimes.legacy, missing, deployment, request).await,
    };
    let mut inputs = runtimes.inputs(deployment);
    let merged = merged_request(deployment, request);
    let operation = match vertex_operation(executor, deployment, &merged, inputs.model.clone()) {
        Some(vertex) => vertex,
        None => OperationRequest::Chat(Box::new(ChatOperation {
            model: inputs.model.clone(),
            request: merged,
            control,
        })),
    };
    let prepared = provider
        .prepare_with_secrets(&operation, &mut inputs, &executor.catalog)
        .await
        .map_err(chat_error)?;
    let started = Instant::now();
    let client = executor
        .client
        .deployments
        .get(&deployment.model_id)
        .unwrap_or(&executor.client);
    let upstream = provider
        .execute(client, &prepared, &inputs)
        .await
        .map_err(|error| posted_error(&prepared, error, runtimes.logging))?;
    let upstream_time = started.elapsed();
    let upstream_headers = upstream.headers().clone();
    let result = provider
        .decode(&prepared, upstream)
        .map_err(|error| posted_error(&prepared, error, runtimes.logging))?;
    let completed = completed_vertex(result, request.model.as_deref())?;
    Ok((completed, upstream_headers, upstream_time))
}

// The vertex composition answers its complete body as bytes; the chat route reads the typed completion.
fn completed_vertex(
    result: OperationResult,
    client_model: Option<&str>,
) -> Result<OperationResult, CallError<ChatError>> {
    let OperationResult::VertexAi(VertexAiResult::Complete { body, .. }) = result else {
        return Ok(result);
    };
    let response: ChatResponse = serde_json::from_slice(&body)
        .map_err(|source| CallError::Route(ChatError::Decode { source }))?;
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        response.for_client(client_model),
    ))))
}

// The provider slug and the model LiteLLM's get_llm_provider splits off a model_list entry's model.
fn vertex_slug(deployment: &ChatDeployment) -> Option<&str> {
    let DeploymentProvider::Unsupported { model } = &deployment.provider else {
        return None;
    };
    model.split_once('/').map(|(slug, _model)| slug)
}

pub(crate) fn vertex_entry(deployment: &ChatDeployment) -> Option<VertexEntry> {
    match vertex_slug(deployment)? {
        "vertex_ai" => Some(VertexEntry::Normal),
        // Gemini chat is B031's beta entry with provider=gemini, selected in the dispatch by the model prefix
        "vertex_ai_beta" | "gemini" => Some(VertexEntry::Beta),
        _ => None,
    }
}

// The vertex_ai operation both chat routes build from the deployment and the executor's startup state.
pub(crate) fn vertex_operation(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &ChatRequest,
    model: String,
) -> Option<OperationRequest> {
    let entry = vertex_entry(deployment)?;
    // the dispatch tells a Studio deployment by the prefix LiteLLM's get_llm_provider strips
    let dispatched_model = if vertex_slug(deployment) == Some("gemini") {
        format!("{MODEL_PREFIX}{model}")
    } else {
        model
    };
    let call = VertexChatRequest {
        entry,
        model: dispatched_model,
        request: request.clone(),
        project: deployment.vertex_project.clone(),
        location: deployment.vertex_location.clone(),
        credentials: deployment.vertex_credentials.clone(),
        project_alias: deployment.vertex_project_alias,
        location_alias: deployment.vertex_location_alias,
        credentials_alias: deployment.vertex_credentials_alias,
        project_secondary: deployment.vertex_project_secondary.clone(),
        location_secondary: deployment.vertex_location_secondary.clone(),
        credentials_secondary: deployment.vertex_credentials_secondary.clone(),
        base_model: deployment.base_model.clone(),
        api_base: (!deployment.api_base.is_empty()).then(|| deployment.api_base.clone()),
        api_key: deployment.api_key.clone(),
        timeout: deployment.timeout,
    };
    Some(OperationRequest::VertexAi(VertexAiRequest {
        call: Box::new(call),
        settings: executor.vertex_dispatch_settings.clone(),
        runtime: executor.vertex_chat.clone(),
    }))
}

// The route's own error where it names the failure; otherwise the provider's error, or the wrong operation, kept as it is
#[derive(Debug, Error)]
pub(crate) enum CallError<Route> {
    #[error(transparent)]
    Route(#[from] Route),
    #[error("the provider call could not run: {source}")]
    Operation {
        #[source]
        source: OperationError,
    },
    #[error("the provider answered a different operation than the one sent")]
    Mismatched,
}

// _complete_xai's except block: a failed send or decode posts on the request's state before the error goes back
pub(crate) fn posted_error(
    prepared: &PreparedRequest,
    error: OperationError,
    logging: Option<&Mutex<LoggingState>>,
) -> CallError<ChatError> {
    if let Some(state) = logging {
        prepared.post_failure(&error, state);
    }
    chat_error(error)
}

pub(crate) fn chat_error(error: OperationError) -> CallError<ChatError> {
    if let Some(failure) = service_failure(&error) {
        let response = Box::new(failure.response());
        return CallError::Route(ChatError::Provider { response });
    }
    let route = match error {
        OperationError::Provider { response } => ChatError::Provider { response },
        OperationError::MissingApiKey => ChatError::MissingApiKey,
        OperationError::Timeout => ChatError::Timeout,
        OperationError::Http { source } => ChatError::Http { source },
        OperationError::Encode { source } => ChatError::Encode { source },
        OperationError::Decode { source, .. } => ChatError::Decode { source },
        OperationError::TooLarge { .. } => ChatError::TooLarge,
        OperationError::UnavailableAdapter { provider }
        | OperationError::UnsupportedOperation { provider, .. } => {
            ChatError::UnsupportedProvider { model: provider }
        }
        OperationError::UnknownProvider { provider } => ChatError::UnknownProvider { provider },
        OperationError::InvalidHeader { name, source } => ChatError::Http {
            source: TransportError::InvalidHeader { name, source },
        },
        OperationError::Parameters {
            source: ParameterError::Unsupported { names, .. },
        } => ChatError::Request {
            source: RequestError::Unsupported {
                name: names.join(", "),
            },
        },
        OperationError::Parameters {
            source: ParameterError::Encode { source },
        } => ChatError::Request {
            source: RequestError::Body { source },
        },
        kept @ (OperationError::TransformRetry(_)
        | OperationError::Parameters { .. }
        | OperationError::RejectedFields { .. }
        | OperationError::Anthropic { .. }) => {
            return CallError::Operation { source: kept };
        }
    };
    CallError::Route(route)
}

pub(crate) mod embedding;
mod tests;

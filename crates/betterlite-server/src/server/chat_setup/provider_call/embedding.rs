use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_config::sections::deployment_request_params::EmbeddingDefaults;
use betterlite_config::sections::mock_response::MockResponse;
use betterlite_config::types::Config;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::operation::embedding::EmbeddingCallInput;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::params::ParameterError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest, EmbeddingResponse};
use betterlite_openai::openai_base_config::Headers;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::azure_dispatch::call_environment::PrepareWithSecrets as _;
use betterlite_provider::azure_dispatch::prepare_with_deployment;
use betterlite_provider::legacy_dispatch::Legacy;
use betterlite_provider::openai_dispatch::{OpenAi, headers::Transport};
use betterlite_provider::operation::embedding::{
    RowOptions, Supported, checked_request, merged_request,
};
use betterlite_provider::operation::{
    EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use secrecy::SecretString;
use serde::Deserialize;

use super::{CallError, Runtimes};
use crate::server::chat_setup::legacy_providers::{Configured, handler};

pub(crate) fn embedding_error(error: OperationError) -> CallError<EmbeddingError> {
    let route = match error {
        OperationError::Provider { response } => EmbeddingError::Provider { response },
        OperationError::MissingApiKey => EmbeddingError::MissingApiKey,
        OperationError::Encode { source } => EmbeddingError::Encode { source },
        OperationError::Decode { source, .. } => EmbeddingError::Decode { source },
        OperationError::UnavailableAdapter { provider }
        | OperationError::UnsupportedOperation { provider, .. } => {
            EmbeddingError::UnsupportedProvider { model: provider }
        }
        OperationError::UnknownProvider { provider } => {
            EmbeddingError::UnknownProvider { provider }
        }
        OperationError::Timeout => EmbeddingError::Http {
            source: HttpError::Timeout,
        },
        OperationError::TooLarge { limit } => EmbeddingError::Http {
            source: HttpError::TooLarge { limit },
        },
        // a header map over the chat caps or a model_list value out of range is input the caller or the operator can fix
        OperationError::Parameters {
            source: ParameterError::Encode { source },
        } => EmbeddingError::Body { source },
        // LiteLLM's UnsupportedParamsError is a 400 the caller can fix
        OperationError::Parameters {
            source: ParameterError::Unsupported { names, .. },
        } => EmbeddingError::Unsupported {
            name: names.join(", "),
        },
        kept @ (OperationError::Http { .. }
        | OperationError::InvalidHeader { .. }
        | OperationError::TransformRetry(_)
        | OperationError::Parameters { .. }
        | OperationError::RejectedFields { .. }
        | OperationError::Anthropic { .. }) => {
            return CallError::Operation { source: kept };
        }
    };
    CallError::Route(route)
}

// The signature routes/embeddings/provider_route.rs still calls, with no self-hosted runtime in reach.
pub(crate) async fn provider_embedding(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
    azure: &Arc<Composition>,
    regional: Option<&Arc<RegionalRuntime>>,
) -> Result<(EmbeddingResponse, HeaderMap, Duration), CallError<EmbeddingError>> {
    provider_embedding_with(
        executor,
        deployment,
        request,
        Runtimes {
            anthropic: None,
            regional,
            self_hosted: None,
            subscription: None,
            azure,
            logging: None,
            legacy: None,
            system_messages_first: false,
        },
        Source::Startup,
    )
    .await
}

pub(crate) enum Source<'client> {
    Startup,
    Catalog {
        client: &'client ProxiedClient,
        configured: Configured,
        row: Box<RowOptions>,
    },
}

impl<'client> Source<'client> {
    pub(crate) fn checked(
        self,
        call: &EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingRequest, CallError<EmbeddingError>> {
        let row = match self {
            Self::Startup => RowOptions::default(),
            Self::Catalog { row, .. } => *row,
        };
        let inputs = Deployment::from_chat(&call.deployment);
        embedding_operation(&call.deployment, &inputs, call.request, row)
            .map(|(sent, _)| sent.request)
    }

    fn inputs(
        self,
        base: &'client ProxiedClient,
        deployment: &ChatDeployment,
        mut runtimes: Runtimes<'_>,
    ) -> (&'client ProxiedClient, Deployment, RowOptions) {
        match self {
            Self::Startup => {
                let client = base.deployments.get(&deployment.model_id).unwrap_or(base);
                (client, runtimes.inputs(deployment), RowOptions::default())
            }
            Self::Catalog {
                client,
                configured,
                row,
            } => {
                // Runtimes::inputs would otherwise read the startup credential flags by ID.
                let legacy = runtimes.legacy.take();
                let mut inputs = runtimes.inputs(deployment);
                inputs.legacy = legacy.map(|all| all.inputs_for(configured));
                (client, inputs, *row)
            }
        }
    }
}

pub(crate) async fn provider_embedding_with(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
    runtimes: Runtimes<'_>,
    source: Source<'_>,
) -> Result<(EmbeddingResponse, HeaderMap, Duration), CallError<EmbeddingError>> {
    let (client, mut inputs, row) = source.inputs(&executor.client, deployment, runtimes);
    let provider = match Provider::from_deployment(deployment, runtimes.azure) {
        Ok(Provider::Legacy(Legacy::LitellmProxy)) => Provider::OpenAi(OpenAi),
        Ok(provider) => provider,
        Err(missing) => return handler::embed(runtimes.legacy, missing, inputs, request).await,
    };
    if matches!(&provider, Provider::Gemini(_)) {
        studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    }
    let (checked, transport) = embedding_operation(deployment, &inputs, request, row)?;
    let operation = OperationRequest::Embedding(Box::new(checked));
    let prepared = if let Provider::Azure(adapter) = &provider {
        prepare_with_deployment(adapter, &operation, &inputs, transport).await
    } else {
        let catalog = &executor.catalog;
        provider
            .prepare_with_secrets(&operation, &mut inputs, catalog)
            .await
            .and_then(|sent| transport.apply(sent))
    }
    .map_err(embedding_error)?;
    let started = Instant::now();
    let upstream = provider
        .execute(client, &prepared, &inputs)
        .await
        .map_err(embedding_error)?;
    let upstream_time = started.elapsed();
    let upstream_headers = upstream.headers().clone();
    let result = provider
        .decode(&prepared, upstream)
        .map_err(embedding_error)?;
    let OperationResult::Embedding(response) = result else {
        return Err(CallError::Mismatched);
    };
    Ok((*response, upstream_headers, upstream_time))
}

// Self-hosted and Studio calls already validate in their own adapters.
fn embedding_operation(
    deployment: &ChatDeployment,
    inputs: &Deployment,
    request: &EmbeddingRequest,
    row: RowOptions,
) -> Result<(EmbeddingOperation, Transport), CallError<EmbeddingError>> {
    let slug = Provider::slug(deployment);
    let (sent, transport) = if Supported::for_provider(slug, &inputs.model).is_some() {
        let (merged, beside) = merged_request(request, row).map_err(embedding_error)?;
        let checked = checked_request(&merged, slug, inputs).map_err(embedding_error)?;
        (checked, beside)
    } else {
        (request.clone(), Transport::default())
    };
    let operation = EmbeddingOperation {
        model: inputs.model.clone(),
        request: sent,
    };
    Ok((operation, transport))
}

// main.py checks the optional params before it answers with a mock, which carries the model without its provider
pub(crate) fn checked_mock(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
    mock: &MockResponse,
    row: RowOptions,
) -> Result<EmbeddingResponse, CallError<EmbeddingError>> {
    let inputs = Deployment::from_chat(deployment);
    embedding_operation(deployment, &inputs, request, row)?;
    let name = deployment.litellm_model.as_str();
    let model = name.split_once('/').map_or(name, |(_, model)| model);
    (executor.mock_embedding)(Some(mock), model)
        .map_err(|error| CallError::Route(EmbeddingError::from(error)))
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct RowSource {
    #[serde(skip)]
    pub params: DeploymentRequestParams,
    #[serde(skip)]
    pub api_version: Option<String>,
    #[serde(skip)]
    pub token: Option<SecretString>,
    pub default_headers: Option<Headers>,
    pub allowed_openai_params: Option<Vec<String>>,
}

impl RowSource {
    pub(crate) fn startup(config: &Config, index: usize) -> Option<Self> {
        let sections = &config.sections;
        let azure = sections.azure_credentials.deployments.get(index)?;
        let params = &config.model_list.get(index)?.litellm_params;
        let requests = &sections.deployment_request_params.deployments;
        Some(Self {
            params: requests.get(index)?.clone(),
            api_version: params.api_version.clone(),
            token: azure.azure_ad_token.clone(),
            default_headers: None,
            allowed_openai_params: None,
        })
    }

    pub(crate) fn options(
        &self,
        defaults: &EmbeddingDefaults,
    ) -> Result<RowOptions, CallError<EmbeddingError>> {
        let encoded = serde_json::to_value(defaults).and_then(serde_json::from_value);
        let mut row: RowOptions =
            encoded.map_err(|source| CallError::Route(EmbeddingError::Encode { source }))?;
        row.user.clone_from(&self.params.user);
        row.extra_body.clone_from(&self.params.extra_body);
        row.api_version.clone_from(&self.api_version);
        row.azure_ad_token.clone_from(&self.token);
        row.default_headers.clone_from(&self.default_headers);
        row.allowed_openai_params
            .clone_from(&self.allowed_openai_params);
        Ok(row)
    }
}

// main.py L6814-L6816: the explicit key, then GOOGLE_API_KEY or GEMINI_API_KEY, then litellm_settings.api_key, without PALM_API_KEY
fn studio_embedding_settings(inputs: &mut Deployment, settings: &VertexDispatchSettings) {
    if inputs.api_key.is_none() {
        inputs.api_key = settings
            .environment_key
            .clone()
            .or_else(|| settings.generic_api_key.clone());
    }
    if inputs.api_base.is_empty()
        && let Some(base) = settings
            .generic_api_base
            .as_deref()
            .or(settings.gemini_api_base.as_deref())
    {
        base.clone_into(&mut inputs.api_base);
    }
}

mod tests;

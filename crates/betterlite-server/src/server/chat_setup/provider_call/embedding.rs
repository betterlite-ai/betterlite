use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use betterlite_config::sections::deployment_request_params::EmbeddingDefaults;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::params::ParameterError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest, EmbeddingResponse};
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::azure_dispatch::call_environment::PrepareWithSecrets as _;
use betterlite_provider::azure_dispatch::prepare_with_deployment;
use betterlite_provider::operation::embedding::{RowOptions, checked_request, merged_request};
use betterlite_provider::operation::{
    EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use secrecy::SecretString;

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
        // the row's own embedding options, which the startup composition does not hold
        row: RowOptions,
    },
}

impl<'client> Source<'client> {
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
                (client, inputs, row)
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
        Ok(provider) => provider,
        Err(missing) => return handler::embed(runtimes.legacy, missing, inputs, request).await,
    };
    if matches!(&provider, Provider::Gemini(_)) {
        studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    }
    let (operation, token) = embedding_operation(deployment, &inputs, request, row)?;
    let prepared = if let Provider::Azure(adapter) = &provider {
        prepare_with_deployment(adapter, &operation, &inputs, token).await
    } else {
        let catalog = &executor.catalog;
        provider
            .prepare_with_secrets(&operation, &mut inputs, catalog)
            .await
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

type Checked = (OperationRequest, Option<SecretString>);

// The openai and azure arms take the row's options under the call, then get_optional_params_embeddings; the other adapters map their own options once.
fn embedding_operation(
    deployment: &ChatDeployment,
    inputs: &Deployment,
    request: &EmbeddingRequest,
    row: RowOptions,
) -> Result<Checked, CallError<EmbeddingError>> {
    let slug = Provider::slug(deployment);
    let checked = matches!(slug, "openai" | "azure");
    let spread = if checked { row } else { RowOptions::default() };
    let (merged, token) = merged_request(request, spread).map_err(embedding_error)?;
    let sent = if checked {
        checked_request(&merged, slug, inputs).map_err(embedding_error)?
    } else {
        merged
    };
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: inputs.model.clone(),
        request: sent,
    }));
    Ok((operation, token))
}

// main.py checks the optional params before it answers with a mock
pub(crate) fn checked_mock(
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
    row: RowOptions,
) -> Result<(), CallError<EmbeddingError>> {
    let inputs = Deployment::from_chat(deployment);
    embedding_operation(deployment, &inputs, request, row).map(drop)
}

// The row's embedding options as the loaded config resolved them, with its api_version and azure_ad_token.
pub(crate) fn row_options(
    defaults: &EmbeddingDefaults,
    api_version: Option<&str>,
    token: Option<&SecretString>,
) -> Result<RowOptions, serde_json::Error> {
    let mut row: RowOptions = serde_json::to_value(defaults).and_then(serde_json::from_value)?;
    row.api_version = api_version.map(str::to_owned);
    row.azure_ad_token = token.cloned();
    Ok(row)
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

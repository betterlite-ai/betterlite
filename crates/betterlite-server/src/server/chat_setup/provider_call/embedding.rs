use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use betterlite_config::sections::deployment_request_params::{
    DeploymentRequestParams, EmbeddingDefaults,
};
use betterlite_config::types::Config;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::operation::embedding::EmbeddingCallInput;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Extra;
use betterlite_models::params::ParameterError;
use betterlite_models::resolution::{CatalogTables, ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest, EmbeddingResponse};
use betterlite_openai::request::EmbeddingRow;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::legacy_dispatch::Legacy;
use betterlite_provider::openai_dispatch::OpenAi;
use betterlite_provider::openai_dispatch::headers::{Transport, is_row_option, merged_request};
use betterlite_provider::operation::embedding::{Supported, checked_request};
use betterlite_provider::operation::{
    EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use secrecy::SecretString;
use serde::Serialize;

use super::{CallError, Runtimes};
use crate::proxy_router::handle::chat_params;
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
    Catalog(&'client ProxiedClient, Configured, Box<EmbeddingRow>),
}

impl<'client> Source<'client> {
    fn inputs(
        self,
        base: &'client ProxiedClient,
        deployment: &ChatDeployment,
        mut runtimes: Runtimes<'_>,
    ) -> (&'client ProxiedClient, Deployment, EmbeddingRow) {
        match self {
            Self::Startup => {
                let client = base.deployments.get(&deployment.model_id).unwrap_or(base);
                (client, runtimes.inputs(deployment), EmbeddingRow::default())
            }
            Self::Catalog(client, configured, options) => {
                // Runtimes::inputs would otherwise read the startup credential flags by ID.
                let legacy = runtimes.legacy.take();
                let mut row = runtimes.inputs(deployment);
                row.legacy = legacy.map(|all| all.inputs_for(configured));
                (client, row, *options)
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
    let slug = Provider::slug(deployment);
    let (checked, transport) = embedding_operation(slug, &inputs, request, row, false)?;
    let operation = OperationRequest::Embedding(Box::new(checked));
    let prepared = transport
        .prepare(&provider, &operation, &mut inputs, &executor.catalog)
        .await
        .map_err(embedding_error)?;
    let started = Instant::now();
    let upstream = provider
        .execute_embedding(client, &prepared, &inputs, &operation)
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

fn embedding_operation(
    slug: &str,
    inputs: &Deployment,
    request: &EmbeddingRequest,
    row: EmbeddingRow,
    bypasses_adapter: bool,
) -> Result<(EmbeddingOperation, Transport), CallError<EmbeddingError>> {
    let (mut sent, mut transport) = merged_request(request, row).map_err(embedding_error)?;
    if Supported::should_check(slug, &inputs.model, bypasses_adapter) {
        sent = checked_request(&sent, slug, inputs).map_err(embedding_error)?;
    }
    transport.route(slug, &mut sent).map_err(embedding_error)?;
    let operation = EmbeddingOperation {
        model: inputs.model.clone(),
        request: sent,
    };
    Ok((operation, transport))
}

// Mocks and the installed Vertex handler bypass the live adapter's validation.
pub(crate) fn validate_without_adapter(
    executor: &ChatExecutor,
    call: &EmbeddingCallInput<'_>,
    row: EmbeddingRow,
) -> Result<EmbeddingRequest, CallError<EmbeddingError>> {
    let deployment = &call.deployment;
    // get_llm_provider checks a bare model's API base before the catalog.
    let resolved = match &deployment.provider {
        DeploymentProvider::Unsupported { model } if !model.contains('/') => {
            let catalog = &executor.model_cost;
            let tables = CatalogTables::new(Arc::clone(catalog));
            let lookup = ResolutionRequest {
                model,
                custom_llm_provider: None,
                api_base: Some(&deployment.api_base),
                api_key: None,
            };
            resolve(&lookup, &tables.context(&catalog.load())).ok()
        }
        DeploymentProvider::OpenAi { .. } | DeploymentProvider::Unsupported { .. } => None,
    };
    let slug = resolved
        .as_ref()
        .map_or_else(|| Provider::slug(deployment), |found| found.provider.slug());
    let inputs = Deployment::from_chat(deployment);
    embedding_operation(slug, &inputs, call.request, row, true).map(|(sent, _)| sent.request)
}

#[derive(Default)]
pub(crate) struct RowSource {
    pub params: DeploymentRequestParams,
    pub api_version: Option<String>,
    pub token: Option<SecretString>,
    pub client: Extra,
}

// A later flattened map wins a shared key, so the typed defaults replace the row's raw values.
#[derive(Serialize)]
struct Options<'row> {
    #[serde(flatten)]
    client: &'row Extra,
    #[serde(flatten)]
    params: &'row DeploymentRequestParams,
    #[serde(flatten)]
    defaults: &'row EmbeddingDefaults,
}

impl RowSource {
    // Both sources spread the router's resolved row, with two call controls, under the typed defaults.
    pub(crate) fn client_options(params: &Extra) -> Extra {
        let mut kept = params.clone();
        kept.retain(|name, _value| {
            matches!(name.as_str(), "allowed_openai_params" | "max_retries") || is_row_option(name)
        });
        kept
    }

    pub(crate) fn startup(config: &Config, index: usize) -> Option<Self> {
        let sections = &config.sections;
        let azure = sections.azure_credentials.deployments.get(index)?;
        let params = &config.model_list.get(index)?.litellm_params;
        let requests = &sections.deployment_request_params.deployments;
        Some(Self {
            params: requests.get(index)?.clone(),
            api_version: params.api_version.clone(),
            token: azure.azure_ad_token.clone(),
            client: Self::client_options(&chat_params(config, index).unwrap_or_default()),
        })
    }

    pub(crate) fn options(
        &self,
        defaults: &EmbeddingDefaults,
    ) -> Result<EmbeddingRow, CallError<EmbeddingError>> {
        let fields = Options {
            params: &self.params,
            defaults,
            client: &self.client,
        };
        let encoded = serde_json::to_value(fields).and_then(serde_json::from_value);
        let mut row: EmbeddingRow =
            encoded.map_err(|source| CallError::Route(EmbeddingError::Encode { source }))?;
        row.api_version.clone_from(&self.api_version);
        row.azure_ad_token.clone_from(&self.token);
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

pub(crate) mod credentials;
pub(crate) mod tests;

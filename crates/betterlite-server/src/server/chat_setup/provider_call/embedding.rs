use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::server::chat_setup::{mock::mock_model_id, selection_executor, vertex_embedding};
use crate::state::{EmbeddingSettings, Embeddings, azure_runtime, shared::Shared};
use betterlite_config::sections::{
    Section as _, azure_credentials, bedrock_settings, mock_response, vertex_embedding_dispatch,
};
use betterlite_config::types::{Config, LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::provider::embedding::{Adapter, Workers};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::Deserializer;
use std::collections::{BTreeMap, BTreeSet};
use std::slice;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_http::error::HttpError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest, EmbeddingResponse};
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::azure_dispatch::call_environment::PrepareWithSecrets as _;
use betterlite_provider::operation::{
    EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::{CallError, Runtimes};
use crate::server::chat_setup::legacy_providers::handler;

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
    )
    .await
}

pub(crate) async fn provider_embedding_with(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
    runtimes: Runtimes<'_>,
) -> Result<(EmbeddingResponse, HeaderMap, Duration), CallError<EmbeddingError>> {
    let provider = match Provider::from_deployment(deployment, runtimes.azure) {
        Ok(provider) => provider,
        Err(missing) => return handler::embed(runtimes.legacy, missing, deployment, request).await,
    };
    let mut inputs = runtimes.inputs(deployment);
    if matches!(&provider, Provider::Gemini(_)) {
        studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    }
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: inputs.model.clone(),
        request: request.clone(),
    }));
    let prepared = provider
        .prepare_with_secrets(&operation, &mut inputs, &executor.catalog)
        .await
        .map_err(embedding_error)?;
    let started = Instant::now();
    let client = executor
        .client
        .deployments
        .get(&deployment.model_id)
        .unwrap_or(&executor.client);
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

pub(crate) fn setup(config: &Config, chat: &ChatExecutor, shared: &Shared) -> Box<Embeddings> {
    let mut failures = BTreeMap::<String, Vec<RowError>>::new();
    let (deployments, rows) = if let Some(router) = shared.router.get() {
        let declared = config
            .model_list
            .iter()
            .filter_map(|row| row.model_info.id.as_deref())
            .collect();
        let inputs = installed_inputs(config, chat, shared);
        router
            .catalog_snapshot()
            .models
            .iter()
            .filter_map(|spec| match installed(spec, &inputs, &declared) {
                Ok(row) => Some(row),
                Err(source) => {
                    tracing::warn!(model = spec.model_name, "invalid embedding row");
                    let errors = failures.entry(spec.model_name.clone()).or_default();
                    errors.push(source);
                    None
                }
            })
            .unzip()
    } else {
        (
            chat.deployments.clone(),
            EmbeddingSettings::configured(config),
        )
    };
    Box::new(Embeddings {
        executor: Arc::new(selection_executor(chat, deployments)),
        workers: Workers::default(),
        rows,
        failures,
    })
}

fn installed_inputs(config: &Config, chat: &ChatExecutor, shared: &Shared) -> RowInputs {
    let mut environment = shared.environment.clone();
    // RowInputs takes the loader's global policy from openai_defaults(config).
    environment.remove("LITELLM_DROP_PARAMS");
    RowInputs::new(
        config,
        environment,
        Arc::clone(&chat.model_cost),
        Arc::new(azure_runtime::build(config)),
    )
}

#[derive(Deserialize)]
#[serde(remote = "LiteLlmParams")]
struct Params {
    ssl_verify: Option<bool>,
    model: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    api_version: Option<String>,
    timeout: Option<f64>,
    stream_timeout: Option<f64>,
    max_retries: Option<u32>,
    rpm: Option<u32>,
    tpm: Option<u32>,
    weight: Option<u32>,
}

#[derive(Serialize)]
struct Document<'row> {
    model_list: [Entry<'row>; 1],
}

#[derive(Serialize)]
struct Entry<'row> {
    litellm_params: &'row JsonObject,
}

fn model_entry(
    spec: &DeploymentSpec,
    declared: &BTreeSet<&str>,
) -> Result<ModelDeployment, RowError> {
    // Serde's flatten buffers fractional timeouts as maps under arbitrary_precision.
    let encoded = serde_json::to_vec(&spec.litellm_params)?;
    let params = Params::deserialize(&mut Deserializer::from_slice(&encoded))?;
    let model_info = ModelInfo {
        id: spec
            .id()
            .filter(|id| declared.contains(*id))
            .map(str::to_owned),
        access_groups: Vec::new(),
    };
    Ok(ModelDeployment {
        model_name: spec.model_name.clone(),
        model_info,
        litellm_params: params,
    })
}

// The catalog has already removed invalid entries and expanded organizations. Keep each surviving row intact.
fn installed(
    spec: &DeploymentSpec,
    inputs: &RowInputs,
    declared: &BTreeSet<&str>,
) -> Result<(ChatDeployment, EmbeddingSettings), RowError> {
    let entry = model_entry(spec, declared)?;
    let mut deployment = inputs.resolve(&entry, &spec.litellm_params)?;
    let row = Entry {
        litellm_params: &spec.litellm_params,
    };
    let document = serde_json::to_vec(&Document { model_list: [row] })?;
    let env = &inputs.environment;
    let mut mocks = serde_json::from_slice::<mock_response::Raw>(&document)?.convert(env)?;
    let mock = mocks.deployments.pop().flatten();
    // Legacy dispatch still indexes its mocks, clients and Vertex settings by the chat ID.
    if Adapter::select(&deployment, &inputs.model_cost.load().catalog).is_some() {
        if let Some(id) = spec.id() {
            id.clone_into(&mut deployment.model_id);
        }
    } else {
        let timeout = mocks.mock_timeouts.pop().unwrap_or_default();
        if (mock.is_some() || timeout)
            && let Some(id) = mock_model_id(&entry, mock.as_ref(), timeout)
        {
            deployment.model_id = id;
        }
        let pins =
            serde_json::from_slice::<vertex_embedding_dispatch::Raw>(&document)?.convert(env)?;
        vertex_embedding::apply_pins(slice::from_mut(&mut deployment), &pins);
    }
    let mut aws = serde_json::from_slice::<bedrock_settings::Raw>(&document)?.convert(env)?;
    let mut azure = serde_json::from_slice::<azure_credentials::Raw>(&document)?.convert(env)?;
    let settings = EmbeddingSettings {
        verify: entry.litellm_params.ssl_verify,
        mock,
        aws: aws.deployments.pop().unwrap_or_default(),
        token: azure.deployments.pop().and_then(|auth| auth.azure_ad_token),
    };
    Ok((deployment, settings))
}

mod tests;

use crate::state::shared::Shared;
use betterlite_config::types::Config;
use betterlite_http::{proxy::ProxiedClient, tls::TlsError};
use betterlite_openai::chat::MockSettings;
use betterlite_provider::provider::embedding::{Adapter, Workers};
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};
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

pub(crate) struct Embeddings {
    pub(crate) executor: ChatExecutor,
    pub(crate) workers: Workers,
    pub(crate) tls: BTreeMap<bool, Result<ProxiedClient, TlsError>>,
}

pub(crate) fn setup(config: &Config, chat: &ChatExecutor, shared: &Shared) -> Box<Embeddings> {
    let mut tls = BTreeMap::new();
    let policy = &chat.client.policy;
    let env = &shared.environment;
    let mut executor = selection_executor(chat);
    let catalog = &chat.model_cost.load().catalog;
    let snapshot = shared.router.get().map(|router| router.catalog_snapshot());
    // A skipped catalog entry must not shift the config indices used for credentials and mocks.
    let mut specs = snapshot.iter().flat_map(|view| &view.models).peekable();
    for (row, entry) in executor.deployments.iter_mut().zip(&config.model_list) {
        let spec = specs.next_if(|item| {
            item.model_name == row.model_group && litellm_model(item) == row.litellm_model
        });
        if Adapter::select(row, catalog).is_none() {
            continue;
        }
        if let Some(id) = spec.and_then(DeploymentSpec::id) {
            id.clone_into(&mut row.model_id);
        }
        let verify = entry.litellm_params.ssl_verify;
        if let Some(setting) = verify.filter(|_| !chat.client.network_mock) {
            tls.entry(setting).or_insert_with(|| {
                ProxiedClient::outbound_for_deployment(policy, config, entry, env)
            });
        }
    }
    Box::new(Embeddings {
        executor,
        workers: Workers::default(),
        tls,
    })
}

fn selection_executor(chat: &ChatExecutor) -> ChatExecutor {
    let rng = chat.random.lock().unwrap_or_else(PoisonError::into_inner);
    ChatExecutor {
        deployments: chat.deployments.clone(),
        client: chat.client.clone(),
        vertex_dispatch_settings: chat.vertex_dispatch_settings.clone(),
        vertex_chat: None,
        model_cost: Arc::clone(&chat.model_cost),
        catalog: chat.catalog.clone(),
        random: Mutex::new(rng.clone()),
        clock: chat.clock,
        next_id: chat.next_id,
        mock: MockSettings::default(),
        mock_chat: chat.mock_chat,
        mock_embedding: chat.mock_embedding,
        redactor: chat.redactor.clone(),
    }
}
mod tests;

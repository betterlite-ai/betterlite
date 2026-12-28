use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use betterlite_config::sections::azure_credentials::DeploymentSettings;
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
use secrecy::ExposeSecret as Secret;
use sha2::{Digest as _, Sha256};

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

pub(crate) fn foundry_id(base: &str, auth: &DeploymentSettings) -> String {
    let mut hash = Sha256::new_with_prefix(base);
    for field in [
        auth.azure_ad_token.as_ref().map(Secret::expose_secret),
        auth.client_secret.as_ref().map(Secret::expose_secret),
        auth.azure_password.as_ref().map(Secret::expose_secret),
        auth.tenant_id.as_deref(),
        auth.client_id.as_deref(),
        auth.azure_username.as_deref(),
        Some(auth.azure_scope.as_str()),
    ] {
        let text = field.unwrap_or_default();
        hash.update(text.len().to_be_bytes());
        hash.update(text);
    }
    hex::encode(hash.finalize())
}
mod tests;

use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{self, EmbeddingError, EmbeddingRequest, EmbeddingResponse};
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use crate::server::chat_setup::provider_call::CallError;
use crate::server::chat_setup::provider_call::embedding::provider_embedding;

use super::embedding_mocks_resolve;

// a configured mock answers first, then the provider framework, with the regional runtime a regional deployment reads
pub(super) async fn embed(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
    azure: &Arc<Composition>,
    regional: Option<&Arc<RegionalRuntime>>,
) -> Result<(EmbeddingResponse, HeaderMap, Duration), CallError<EmbeddingError>> {
    let (mut response, headers, upstream_time) =
        if embedding_mocks_resolve(executor, deployment, request)? {
            let outcome = embedding::send(executor, deployment, request).await?;
            (
                outcome.response,
                outcome.upstream.headers,
                outcome.upstream_time,
            )
        } else {
            provider_embedding(executor, deployment, request, azure, regional).await?
        };
    // common_request_processing._override_openai_response_model answers the model the client named
    if let Some(model) = request.model.as_deref() {
        model.clone_into(&mut response.model);
    }
    Ok((response, headers, upstream_time))
}

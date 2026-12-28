use super::{EmbeddingError, client_mock};
use axum::http::HeaderMap;
use betterlite_http::proxy::ProxiedClient;
use std::sync::Arc;
use std::time::Duration;

use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult,
};
use betterlite_openai::chat::deployment::Provider as DeploymentProvider;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::provider::embedding::{Adapter, Context};
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;

use super::embedding_mocks_resolve;
use super::provider_route::embed as provider_embed;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::chat_setup::provider_call::embedding::provider_embedding_with;

pub(super) struct Bound(pub Arc<ServerState>, pub Arc<dyn EmbeddingCall>, pub usize);
type Outcome = Result<EmbeddingResult, EmbeddingFailure>;
#[async_trait]
impl EmbeddingCall for Bound {
    async fn embed(&self, call: EmbeddingCallInput<'_>) -> Outcome {
        let Self(server, other, index) = self;
        let executor = &server.executor;
        let catalog = &executor.model_cost.load().catalog;
        let Some((adapter, model)) = Adapter::select(&call.deployment, catalog) else {
            return other.embed(call).await;
        };
        let config = &server.config;
        let mocks = &config.sections.mock_response.deployments;
        let (requested, _) = client_mock(&call.request.passthrough, executor.mock.permission)
            .map_err(|source| EmbeddingError::Body { source })?;
        let configured = mocks.get(*index).and_then(Option::as_ref);
        if let Some(mock) = requested.as_ref().or(configured) {
            let response =
                (executor.mock_embedding)(Some(mock), model).map_err(EmbeddingError::from)?;
            return Ok(EmbeddingResult {
                response,
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            });
        }
        let runtimes = server.embedding_runtimes();
        let context = Context {
            client: client(server, *index)?,
            shared: runtimes.anthropic.map(Arc::as_ref),
            azure: runtimes.azure,
            workers: &server.embeddings.workers,
            index: *index,
            config,
        };
        Ok(Box::pin(adapter.embed(model, &call, context)).await?)
    }
}

fn client(server: &ServerState, index: usize) -> Result<&ProxiedClient, EmbeddingFailure> {
    let rows = &server.config.model_list;
    let row = rows.get(index).ok_or(EmbeddingFailure::Mismatched)?;
    let tls = &server.embeddings.tls;
    let policy = row.litellm_params.ssl_verify;
    match policy.and_then(|verify| tls.get(&verify)) {
        Some(Ok(selected)) => Ok(selected),
        Some(Err(error)) => Err(EmbeddingFailure::Internal {
            message: error.to_string(),
        }),
        None => Ok(&server.executor.client),
    }
}

// the existing embedding implementation, reached through the dispatch pipeline's port
struct EmbeddingCalls {
    executor: Arc<ChatExecutor>,
    azure: Arc<Composition>,
    regional: Option<Arc<RegionalRuntime>>,
    self_hosted: Option<Arc<SelfHostedRuntime>>,
    subscription: Option<Arc<SubscriptionRuntime>>,
    legacy: Option<Arc<LegacyProviders>>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
}

#[async_trait]
impl EmbeddingCall for EmbeddingCalls {
    async fn embed(
        &self,
        call: EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        let mocked = embedding_mocks_resolve(&self.executor, &call.deployment, call.request)
            .map_err(EmbeddingFailure::Route)?;
        if let Some(installed) = self.vertex_call(&call, mocked) {
            return installed.embed(call).await;
        }
        let answered = if mocked {
            provider_embed(
                &self.executor,
                &call.deployment,
                call.request,
                &self.azure,
                self.regional.as_ref(),
            )
            .await
        } else {
            provider_embedding_with(
                &self.executor,
                &call.deployment,
                call.request,
                Runtimes {
                    anthropic: None,
                    regional: self.regional.as_ref(),
                    self_hosted: self.self_hosted.as_ref(),
                    subscription: self.subscription.as_ref(),
                    azure: &self.azure,
                    logging: None,
                    legacy: self.legacy.as_ref(),
                    system_messages_first: false,
                },
            )
            .await
        };
        let (response, upstream_headers, upstream_time) =
            answered.map_err(super::embedding_port_failure)?;
        Ok(EmbeddingResult {
            response,
            upstream_headers,
            upstream_time,
        })
    }
}

impl EmbeddingCalls {
    // a vertex_ai deployment reaches the installed Vertex call unless a configured mock answers first, as on every other provider
    fn vertex_call<'source>(
        &'source self,
        call: &EmbeddingCallInput<'_>,
        mocked: bool,
    ) -> Option<&'source Arc<dyn EmbeddingCall>> {
        let vertex_wire = matches!(
            &call.deployment.provider,
            DeploymentProvider::Unsupported { model } if model.starts_with("vertex_ai/")
        );
        if mocked || !vertex_wire {
            return None;
        }
        self.vertex.as_ref()
    }
}

pub(super) fn calls(
    executor: Arc<ChatExecutor>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    runtimes: Runtimes<'_>,
) -> Arc<dyn EmbeddingCall> {
    Arc::new(EmbeddingCalls {
        executor,
        azure: Arc::clone(runtimes.azure),
        regional: runtimes.regional.cloned(),
        self_hosted: runtimes.self_hosted.cloned(),
        subscription: runtimes.subscription.cloned(),
        legacy: runtimes.legacy.cloned(),
        vertex,
    })
}

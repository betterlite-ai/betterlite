use std::sync::Arc;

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

type Next = Arc<dyn EmbeddingCall>;
pub(super) struct Bound(pub(super) Arc<ServerState>, pub(super) Next);
type Outcome = Result<EmbeddingResult, EmbeddingFailure>;
#[async_trait]
impl EmbeddingCall for Bound {
    async fn embed(&self, mut call: EmbeddingCallInput<'_>) -> Outcome {
        let Self(server, other) = self;
        let view = &server.embeddings;
        let row = &call.deployment;
        let catalog = &view.executor.model_cost.load().catalog;
        let rows = &view.executor.deployments;
        if let Some((adapter, model)) = Adapter::select(row, catalog)
            && let Some(index) = rows.iter().position(|entry| entry.model_id == row.model_id)
            && let Some(original) = server.executor.deployments.get(index)
        {
            if embedding_mocks_resolve(&server.executor, original, call.request)? {
                call.deployment.model_id.clone_from(&original.model_id);
                return other.embed(call).await;
            }
            let client = &view.executor.client;
            let key = format!("embedding:{index}");
            let runtimes = server.embedding_runtimes();
            let context = Context {
                client: client.deployments.get(&key).unwrap_or(client),
                shared: runtimes.anthropic.map(Arc::as_ref),
                azure: runtimes.azure,
                workers: &view.workers,
                index,
                config: &server.config,
            };
            return Ok(Box::pin(adapter.embed(model, &call, context)).await?);
        }
        other.embed(call).await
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

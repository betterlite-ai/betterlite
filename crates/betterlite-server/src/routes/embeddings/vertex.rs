use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult,
};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::Provider as DeploymentProvider;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::provider::Provider;
use betterlite_provider::provider::embedding::{Adapter, Context, Workers};
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;
use secrecy::{ExposeSecret as _, SecretString};

use super::embedding_mocks_resolve;
use super::provider_route::embed as provider_embed;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::chat_setup::provider_call::embedding::provider_embedding_with;
use crate::state::ServerState;

type Outcome = Result<EmbeddingResult, EmbeddingFailure>;
pub(super) struct WithCredentials(
    pub(super) Arc<ServerState>,
    pub(super) Arc<dyn EmbeddingCall>,
);

#[async_trait]
impl EmbeddingCall for WithCredentials {
    async fn embed(&self, mut call: EmbeddingCallInput<'_>) -> Outcome {
        let Self(server, calls) = self;
        bind_key(server, &mut call.deployment);
        calls.embed(call).await
    }
}

fn bind_key(server: &ServerState, row: &mut ChatDeployment) {
    let config = &server.config.sections;
    let empty = |key: &SecretString| key.expose_secret().is_empty();
    let global = config.azure_provider_globals.globals.api_key.as_ref();
    let env = config.foundry_credentials.api_key.as_ref();
    let hub = &config.model_hub_credentials.inner.huggingface_key;
    match (Provider::slug(row), row.api_key.as_ref().is_none_or(empty)) {
        ("huggingface", true) => row.api_key = hub.as_ref().filter(|key| !empty(key)).cloned(),
        ("azure_ai", true) if global.is_none_or(empty) && env.is_none_or(empty) => {
            let rows = server.executor.deployments.iter();
            row.api_key = rows
                .zip(&config.azure_credentials.deployments)
                .find(|(deployment, _)| deployment.model_id == row.model_id)
                .and_then(|(_, auth)| auth.azure_ad_token.clone());
        }
        _ => {}
    }
}

// the existing embedding implementation, reached through the dispatch pipeline's port
struct EmbeddingCalls {
    executor: Arc<ChatExecutor>,
    azure: Arc<Composition>,
    anthropic: Option<Arc<AnthropicRuntime>>,
    workers: Workers,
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
        let catalog = &self.executor.model_cost.load().catalog;
        if !mocked && let Some((adapter, model)) = Adapter::select(&call.deployment, catalog) {
            let client = &self.executor.client;
            let id = &call.deployment.model_id;
            let context = Context {
                client: client.deployments.get(id).unwrap_or(client),
                shared: self.anthropic.as_deref(),
                azure: &self.azure,
                workers: &self.workers,
            };
            return Ok(Box::pin(adapter.embed(model, &call, context)).await?);
        }
        self.fallback(call, mocked).await
    }
}
impl EmbeddingCalls {
    async fn fallback(&self, call: EmbeddingCallInput<'_>, mocked: bool) -> Outcome {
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
                    anthropic: self.anthropic.as_ref(),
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
        anthropic: runtimes.anthropic.cloned(),
        workers: Workers::default(),
        regional: runtimes.regional.cloned(),
        self_hosted: runtimes.self_hosted.cloned(),
        subscription: runtimes.subscription.cloned(),
        legacy: runtimes.legacy.cloned(),
        vertex,
    })
}

use crate::state::ServerState;
use axum::http::HeaderMap;
use betterlite_config::sections::{bedrock_settings::AwsSettings, mock_response::MockResponse};
use betterlite_config::tls::TlsPolicy;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::tls::TlsError;
use betterlite_provider::provider::embedding::{Adapter, Context};
use secrecy::SecretString;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::task::JoinError;

use async_trait::async_trait;
use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult,
};
use betterlite_openai::chat::client_mock;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;

use super::EmbeddingState;
use super::embedding_port_failure;
use super::provider_route::embed as provider_embed;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::policy_key;
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::chat_setup::provider_call::embedding::provider_embedding_with;

// the existing embedding implementation, reached through the dispatch pipeline's port
struct EmbeddingCalls {
    executor: Arc<ChatExecutor>,
    azure: Arc<Composition>,
    anthropic: Option<Arc<AnthropicRuntime>>,
    regional: Option<Arc<RegionalRuntime>>,
    self_hosted: Option<Arc<SelfHostedRuntime>>,
    subscription: Option<Arc<SubscriptionRuntime>>,
    legacy: Option<Arc<LegacyProviders>>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
}

#[async_trait]
impl EmbeddingCall for EmbeddingCalls {
    async fn embed(&self, call: EmbeddingCallInput<'_>) -> Outcome {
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
            let runtimes = Runtimes {
                anthropic: self.anthropic.as_ref(),
                regional: self.regional.as_ref(),
                self_hosted: self.self_hosted.as_ref(),
                subscription: self.subscription.as_ref(),
                azure: &self.azure,
                logging: None,
                legacy: self.legacy.as_ref(),
                system_messages_first: false,
            };
            let row = &call.deployment;
            provider_embedding_with(&self.executor, row, call.request, None, runtimes).await
        };
        let (response, upstream_headers, upstream_time) =
            answered.map_err(embedding_port_failure)?;
        Ok(EmbeddingResult {
            response,
            upstream_headers,
            upstream_time,
        })
    }
}

pub(super) fn embedding_mocks_resolve(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
) -> Result<bool, EmbeddingError> {
    let (client_response, client_tool_calls) =
        client_mock(&request.passthrough, executor.mock.permission)
            .map_err(|source| EmbeddingError::Body { source })?;
    let resolved = resolve_mock(
        executor.mock.responses.get(&deployment.model_id),
        client_response.as_ref(),
        client_tool_calls.as_deref(),
        None,
    );
    Ok(resolved.and_then(|plan| plan.response).is_some())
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

pub(crate) fn calls(
    executor: Arc<ChatExecutor>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    runtimes: Runtimes<'_>,
) -> Arc<dyn EmbeddingCall> {
    Arc::new(EmbeddingCalls {
        executor,
        azure: Arc::clone(runtimes.azure),
        anthropic: runtimes.anthropic.cloned(),
        regional: runtimes.regional.cloned(),
        self_hosted: runtimes.self_hosted.cloned(),
        subscription: runtimes.subscription.cloned(),
        legacy: runtimes.legacy.cloned(),
        vertex,
    })
}

pub(super) type Policies = [OnceCell<ProxiedClient>; 2];

pub(super) fn policies(chat: &ChatExecutor) -> Policies {
    [false, true].map(|verify| {
        let key = policy_key(&chat.deployments, verify);
        OnceCell::new_with(chat.client.deployments.get(&key).cloned())
    })
}

#[derive(Debug, thiserror::Error)]
enum ClientError {
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error("the TLS client worker failed")]
    Worker(#[from] JoinError),
}

async fn override_client(server: &ServerState, verify: bool) -> Result<ProxiedClient, ClientError> {
    let base = &server.executor.client;
    let environment = &server.shared.environment;
    let tls =
        TlsPolicy::resolve(&server.config, environment, Some(verify)).map_err(TlsError::from)?;
    if tls == TlsPolicy::resolve(&server.config, environment, None).map_err(TlsError::from)? {
        return Ok(base.clone());
    }
    let policy = Arc::clone(&base.policy);
    // A catalog refresh can introduce a policy that startup never needed to validate.
    let mut client = base
        .tracker
        .spawn_blocking(move || ProxiedClient::outbound_with_tls(&policy, &tls))
        .await??;
    client.tracker = base.tracker.clone();
    Ok(client)
}

pub(super) struct Settings {
    pub verify: Option<bool>,
    pub mock: Option<MockResponse>,
    pub aws: AwsSettings,
    pub token: Option<SecretString>,
}
pub(super) struct Selected(pub EmbeddingState, pub Arc<ServerState>, pub Settings);
type Outcome = Result<EmbeddingResult, EmbeddingFailure>;
#[async_trait]
impl EmbeddingCall for Selected {
    async fn embed(&self, call: EmbeddingCallInput<'_>) -> Outcome {
        let Self(state, server, settings) = self;
        let chat = &server.executor;
        // The stepped route strips client mock controls before selection.
        if let Some(mock) = &settings.mock {
            let name = call.deployment.litellm_model.as_str();
            let model = name.split_once('/').map_or(name, |(_, model)| model);
            let response =
                (chat.mock_embedding)(Some(mock), model).map_err(EmbeddingError::from)?;
            return Ok(EmbeddingResult {
                response,
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            });
        }
        if let DeploymentProvider::Unsupported { model } = &call.deployment.provider
            && model.starts_with("vertex_ai/")
            && let Some(vertex) = &state.vertex
        {
            return vertex.embed(call).await;
        }
        let client = match settings.verify {
            Some(verify) if !chat.client.network_mock => {
                let [disabled, enabled] = state.policies.as_ref();
                let policy = if verify { enabled } else { disabled };
                policy
                    .get_or_try_init(|| override_client(server, verify))
                    .await
                    .map_err(|error| EmbeddingFailure::Internal {
                        message: error.to_string(),
                    })?
            }
            Some(_) | None => &chat.client,
        };
        self.send(call, client).await
    }
}
impl Selected {
    async fn send(&self, call: EmbeddingCallInput<'_>, client: &ProxiedClient) -> Outcome {
        let Self(state, server, settings) = self;
        let runtimes = server.embedding_runtimes();
        let chat = &server.executor;
        let catalog = &chat.model_cost.load().catalog;
        if let Some((adapter, model)) = Adapter::select(&call.deployment, catalog) {
            let context = Context {
                client,
                shared: server.anthropic_runtime.runtime.as_deref().ok(),
                azure: runtimes.azure,
                workers: &state.workers,
                settings: &settings.aws,
                token: settings.token.as_ref(),
                config: &server.config,
            };
            return Ok(Box::pin(adapter.embed(model, &call, context)).await?);
        }
        let row = &call.deployment;
        let sent = provider_embedding_with(chat, row, call.request, Some(client), runtimes);
        let (response, upstream_headers, upstream_time) =
            sent.await.map_err(embedding_port_failure)?;
        Ok(EmbeddingResult {
            response,
            upstream_headers,
            upstream_time,
        })
    }
}

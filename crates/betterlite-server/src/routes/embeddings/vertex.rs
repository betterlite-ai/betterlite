use std::collections::BTreeMap;
use std::sync::Arc;
use std::{ptr, time::Duration};

use crate::state::ServerState;
use axum::http::HeaderMap;
use betterlite_config::sections::deployment_request_params::{
    EmbeddingDefaults, Raw as RawDefaults,
};
use betterlite_config::sections::{
    Section as _, azure_credentials, bedrock_settings, bedrock_settings::AwsSettings,
    mock_response::MockResponse,
};
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::source::CatalogStore;
use betterlite_provider::provider::embedding::{Adapter, Context, internal};
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::fields::text as parameter;
use secrecy::SecretString;
use tokio::sync::OnceCell;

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
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;

use super::EmbeddingState;
use super::embedding_port_failure;
use super::provider_route::embed as provider_embed;
use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::policy_key;
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::chat_setup::provider_call::embedding::provider_embedding_with;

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
        regional: runtimes.regional.cloned(),
        self_hosted: runtimes.self_hosted.cloned(),
        subscription: runtimes.subscription.cloned(),
        legacy: runtimes.legacy.cloned(),
        vertex,
    })
}
pub(super) type Policies = [OnceCell<ProxiedClient>; 2];
pub(super) fn policies(chat: &ChatExecutor) -> Policies {
    let [off, on] = [false, true].map(|verify| policy_key(&chat.deployments, verify));
    [&off, &on].map(|key| OnceCell::new_with(chat.client.deployments.get(key).cloned()))
}
async fn pooled(server: &ServerState, verify: bool) -> Result<ProxiedClient, EmbeddingError> {
    let base = &server.executor.client;
    let resolve = |value| TlsPolicy::resolve(&server.config, &server.shared.environment, value);
    let tls = resolve(Some(verify)).map_err(internal)?;
    if tls == resolve(None).map_err(internal)? {
        return Ok(base.clone());
    }
    let policy = Arc::clone(&base.policy);
    let task = base
        .tracker
        .spawn_blocking(move || ProxiedClient::outbound_with_tls(&policy, &tls));
    let mut client = task.await.map_err(internal)?.map_err(internal)?;
    client.tracker = base.tracker.clone();
    Ok(client)
}
pub(super) struct Settings {
    pub verify: Option<bool>,
    pub mock: Option<MockResponse>,
    pub aws: AwsSettings,
    pub token: Option<SecretString>,
    pub defaults: EmbeddingDefaults,
}
pub(super) fn startup_settings(server: &ServerState, row: &ChatDeployment) -> Option<Settings> {
    Adapter::select(row, &server.executor.model_cost)?;
    let mut rows = server.executor.deployments.iter();
    let index = rows.position(|candidate| ptr::addr_eq(candidate, row))?;
    let (config, sections) = (&server.config, &server.config.sections);
    let azure = sections.azure_credentials.deployments.get(index)?;
    let defaults = sections.deployment_request_params.embeddings.get(index)?;
    Some(Settings {
        verify: config.model_list.get(index)?.litellm_params.ssl_verify,
        mock: sections.mock_response.deployments.get(index)?.clone(),
        aws: sections.bedrock_settings.deployments.get(index)?.clone(),
        token: azure.azure_ad_token.clone(),
        defaults: defaults.clone(),
    })
}
pub(super) struct Selected(pub EmbeddingState, pub Arc<ServerState>, pub Settings);
type Outcome = Result<EmbeddingResult, EmbeddingFailure>;
#[async_trait]
impl EmbeddingCall for Selected {
    async fn embed(&self, call: EmbeddingCallInput<'_>) -> Outcome {
        let Self(state, server, settings) = self;
        let chat = &server.executor;
        if let Some(mock) = &settings.mock {
            let name = call.deployment.litellm_model.as_str();
            let model = name.split_once('/').map_or(name, |(_, model)| model);
            let reply = (chat.mock_embedding)(Some(mock), model);
            return Ok(EmbeddingResult {
                response: reply.map_err(EmbeddingError::from)?,
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            });
        }
        let Some((adapter, model)) = Adapter::select(&call.deployment, &chat.model_cost) else {
            return state.calls.embed(call).await;
        };
        let client = match settings.verify {
            Some(verify) if !chat.client.network_mock => {
                let [disabled, enabled] = state.policies.as_ref();
                let policy = if verify { enabled } else { disabled };
                policy.get_or_try_init(|| pooled(server, verify)).await?
            }
            Some(_) | None => &chat.client,
        };
        let context = Context {
            client,
            shared: server.anthropic_runtime.runtime.as_deref().ok(),
            azure: &server.azure_runtime.composition,
            workers: &state.workers,
            settings: &settings.aws,
            token: settings.token.as_ref(),
            hub: &server.config.sections.model_hub_credentials.inner,
            defaults: &settings.defaults,
        };
        Ok(Box::pin(adapter.embed(model, &call, context)).await?)
    }
}
pub(super) fn spec_adapter(row: &Spec, costs: &Arc<CatalogStore>) -> Option<Adapter> {
    let name = litellm_model(row);
    let declared = parameter(&row.litellm_params, "custom_llm_provider");
    let explicit = declared
        .filter(|provider| !provider.is_empty() && name.split('/').next() != Some(*provider));
    let full = explicit.map(|provider| format!("{provider}/{name}"));
    Adapter::named(full.as_deref().unwrap_or(name), costs).map(|(adapter, _)| adapter)
}
type Resolved = Result<(ChatDeployment, Settings), RowError>;
pub(super) fn resolve(server: &ServerState, spec: &Spec) -> Resolved {
    let params = &spec.litellm_params;
    let encoded = serde_json::to_vec(params)?;
    let entry = ModelDeployment {
        model_name: spec.model_name.clone(),
        model_info: ModelInfo {
            id: spec.id().map(str::to_owned),
            access_groups: Vec::new(),
        },
        litellm_params: Params::deserialize(&mut serde_json::Deserializer::from_slice(&encoded))?,
    };
    let azure_api = Arc::clone(&server.azure_runtime.composition);
    let costs = Arc::clone(&server.executor.model_cost);
    let mut env = server.shared.environment.clone();
    // RowInputs inherits ConfigLoader's normalized policy through OpenAiDefaults.
    env.remove("LITELLM_DROP_PARAMS");
    let inputs = RowInputs::new(&server.config, env, costs, azure_api);
    let deployment = inputs.resolve(&entry, params)?;
    let document = serde_json::to_string(&BTreeMap::from([("model_list", [spec.to_json()])]))?;
    let lookup = &inputs.environment;
    let mut aws = serde_json::from_str::<bedrock_settings::Raw>(&document)?.convert(lookup)?;
    let mut azure = serde_json::from_str::<azure_credentials::Raw>(&document)?.convert(lookup)?;
    let (raw, _) = RawDefaults::parse(&document)?;
    let mut defaults = raw.convert(lookup)?.embeddings;
    let settings = Settings {
        verify: entry.litellm_params.ssl_verify,
        mock: serde_json::from_slice(&serde_json::to_vec(&params.get("mock_response"))?)?,
        aws: aws.deployments.pop().unwrap_or_default(),
        token: azure.deployments.pop().and_then(|auth| auth.azure_ad_token),
        defaults: defaults.pop().unwrap_or_default(),
    };
    Ok((deployment, settings))
}
// Direct deserialization keeps fractional timeouts numeric under serde_json's arbitrary_precision.
#[derive(serde::Deserialize)]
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

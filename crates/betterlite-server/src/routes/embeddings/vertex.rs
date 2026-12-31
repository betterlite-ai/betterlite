use std::{collections::BTreeSet, ptr, sync::Arc, time::Duration};

use crate::state::ServerState;
use axum::http::HeaderMap;
use betterlite_config::loader::parse_deployment;
use betterlite_config::sections::deployment_request_params::{
    EmbeddingDefaults, Raw as RawDefaults,
};
use betterlite_config::sections::{Section as _, azure_credentials, bedrock_settings};
use betterlite_config::sections::{bedrock_settings::AwsSettings, mock_response::MockResponse};
use betterlite_config::tls::TlsPolicy;
use betterlite_http::proxy::ProxiedClient;
use betterlite_provider::provider::embedding::{Adapter, Context, internal};
use betterlite_provider::{prepared::deployment::Deployment, provider::Provider};
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use tokio::sync::OnceCell;

use async_trait::async_trait;
use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::operation::embedding::{EmbeddingCall, EmbeddingCallInput};
use betterlite_core::operation::embedding::{EmbeddingFailure, EmbeddingResult};
use betterlite_openai::chat::client_mock;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;
use betterlite_provider::{azure_dispatch::call::Composition, operation::embedding::RowOptions};

use super::provider_route::embed as provider_embed;
use super::{EmbeddingState, embedding_port_failure, wildcard};
use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::server::chat_setup::legacy_providers::{Configured, LegacyProviders};
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::chat_setup::provider_call::embedding::{Source, embedding_operation};
use crate::server::chat_setup::provider_call::embedding::{provider_embedding_with, row_options};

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
    async fn embed(&self, call: EmbeddingCallInput<'_>) -> Outcome {
        let runtimes = Runtimes {
            anthropic: None,
            regional: self.regional.as_ref(),
            self_hosted: self.self_hosted.as_ref(),
            subscription: self.subscription.as_ref(),
            azure: &self.azure,
            logging: None,
            legacy: self.legacy.as_ref(),
            system_messages_first: false,
        };
        let vertex = self.vertex.as_ref();
        legacy(&self.executor, vertex, runtimes, call, Source::Startup).await
    }
}

async fn legacy(
    executor: &ChatExecutor,
    vertex: Option<&Arc<dyn EmbeddingCall>>,
    runtimes: Runtimes<'_>,
    call: EmbeddingCallInput<'_>,
    source: Source<'_>,
) -> Outcome {
    let row = &call.deployment;
    // A selected row has already resolved both request and deployment mocks.
    let answered = if matches!(source, Source::Startup)
        && embedding_mocks_resolve(executor, row, call.request)?
    {
        let inputs = Deployment::from_chat(row);
        embedding_operation(row, &inputs, call.request, RowOptions::default())
            .map_err(embedding_port_failure)?;
        let (azure, regional) = (runtimes.azure, runtimes.regional);
        provider_embed(executor, row, call.request, azure, regional).await
    } else if let Some(installed) = vertex
        && matches!(&row.provider, DeploymentProvider::Unsupported { model } if model.starts_with("vertex_ai/"))
    {
        return installed.embed(call).await;
    } else {
        provider_embedding_with(executor, row, call.request, runtimes, source).await
    };
    let (response, upstream_headers, upstream_time) = answered.map_err(embedding_port_failure)?;
    Ok(EmbeddingResult {
        response,
        upstream_headers,
        upstream_time,
    })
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
pub(super) async fn pooled(
    server: &ServerState,
    verify: bool,
) -> Result<ProxiedClient, EmbeddingError> {
    let chat = &server.executor;
    let base = &chat.client;
    let mut ids = BTreeSet::new();
    let rows = chat.deployments.iter().zip(&server.config.model_list);
    // The startup pool stores the last row for duplicate IDs.
    for (row, entry) in rows.rev() {
        if ids.insert(&row.model_id)
            && entry.litellm_params.ssl_verify == Some(verify)
            && let Some(client) = base.deployments.get(&row.model_id)
        {
            return Ok(client.clone());
        }
    }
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
    pub configured: Configured,
    pub mock: Option<MockResponse>,
    pub aws: AwsSettings,
    pub defaults: EmbeddingDefaults,
    pub row: RowOptions,
}
pub(super) fn startup_settings(server: &ServerState, row: &ChatDeployment) -> Option<Settings> {
    let is_selected = |candidate: &ChatDeployment| ptr::addr_eq(candidate, row);
    let index = server.executor.deployments.iter().position(is_selected)?;
    let (config, sections) = (&server.config, &server.config.sections);
    let azure = sections.azure_credentials.deployments.get(index)?;
    let defaults = sections.deployment_request_params.embeddings.get(index)?;
    let params = &config.model_list.get(index)?.litellm_params;
    let spread = matches!(Provider::slug(row), "openai" | "azure");
    if !spread && Adapter::select(row, &server.executor.model_cost).is_none() {
        return None;
    }
    let token = azure.azure_ad_token.as_ref();
    let options = row_options(defaults, params.api_version.as_deref(), token).ok()?;
    Some(Settings {
        verify: params.ssl_verify,
        configured: Configured::from(params),
        mock: sections.mock_response.deployments.get(index)?.clone(),
        aws: sections.bedrock_settings.deployments.get(index)?.clone(),
        defaults: defaults.clone(),
        row: options,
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
            // main.py checks the optional params before it answers with a mock
            let inputs = Deployment::from_chat(&call.deployment);
            let row = settings.row.clone();
            embedding_operation(&call.deployment, &inputs, call.request, row)
                .map_err(embedding_port_failure)?;
            let name = call.deployment.litellm_model.as_str();
            let model = name.split_once('/').map_or(name, |(_, model)| model);
            return Ok(EmbeddingResult {
                response: (chat.mock_embedding)(Some(mock), model).map_err(EmbeddingError::from)?,
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            });
        }
        let Some((adapter, model)) = Adapter::select(&call.deployment, &chat.model_cost) else {
            let runtimes = server.embedding_runtimes();
            let providers = &server.shared.legacy_providers;
            // A custom handler uses the selected credentials but never sends through the HTTP client.
            let custom = Provider::from_deployment(&call.deployment, runtimes.azure)
                .is_err_and(|missing| providers.custom_handler(missing).is_ok());
            let client = if custom {
                &chat.client
            } else {
                self.context().await?.client
            };
            let selected = Source::Catalog {
                client,
                configured: settings.configured,
                row: settings.row.clone(),
            };
            let vertex = state.vertex.as_ref();
            return Box::pin(legacy(chat, vertex, runtimes, call, selected)).await;
        };
        let context = self.context().await?;
        if matches!(adapter, Adapter::Bedrock) {
            wildcard::bedrock(model, call.request, context.defaults)?;
        }
        Ok(Box::pin(adapter.embed(model, &call, context)).await?)
    }
}

impl Selected {
    async fn context(&self) -> Result<Context<'_>, EmbeddingError> {
        let Self(state, server, settings) = self;
        let chat = &server.executor;
        let client = match settings.verify {
            Some(verify) if !chat.client.network_mock => {
                let [disabled, enabled] = state.policies.as_ref();
                let policy = if verify { enabled } else { disabled };
                policy.get_or_try_init(|| pooled(server, verify)).await?
            }
            Some(_) | None => &chat.client,
        };
        Ok(Context {
            client,
            shared: server.anthropic_runtime.runtime.as_deref().ok(),
            azure: &server.azure_runtime.composition,
            workers: &state.workers,
            settings: &settings.aws,
            token: settings.row.azure_ad_token.as_ref(),
            hub: &server.config.sections.model_hub_credentials.inner,
            defaults: &settings.defaults,
        })
    }
}
type Resolved = Result<(ChatDeployment, Settings), RowError>;
pub(super) fn resolve(server: &ServerState, spec: &Spec) -> Resolved {
    let params = &spec.litellm_params;
    let encoded = serde_json::to_string(&spec.to_json())?;
    let azure_api = Arc::clone(&server.azure_runtime.composition);
    let costs = Arc::clone(&server.executor.model_cost);
    let mut env = server.shared.environment.clone();
    // RowInputs inherits ConfigLoader's normalized policy through OpenAiDefaults.
    env.remove("LITELLM_DROP_PARAMS");
    let inputs = RowInputs::new(&server.config, env, costs, azure_api);
    let lookup = &inputs.environment;
    let entry = parse_deployment(&encoded, lookup)?;
    let deployment = inputs.resolve(&entry, params)?;
    let mut settings = Settings {
        verify: entry.litellm_params.ssl_verify,
        configured: Configured::from(&entry.litellm_params),
        mock: serde_json::from_slice(&serde_json::to_vec(&params.get("mock_response"))?)?,
        aws: AwsSettings::default(),
        defaults: EmbeddingDefaults::default(),
        row: RowOptions::default(),
    };
    let spread = matches!(Provider::slug(&deployment), "openai" | "azure");
    if !spread && Adapter::select(&deployment, &inputs.model_cost).is_none() {
        return Ok((deployment, settings));
    }
    let document = format!(r#"{{"model_list":[{encoded}]}}"#);
    let mut aws = serde_json::from_str::<bedrock_settings::Raw>(&document)?.convert(lookup)?;
    let mut azure = serde_json::from_str::<azure_credentials::Raw>(&document)?.convert(lookup)?;
    let (raw, _) = RawDefaults::parse(&document)?;
    settings.defaults = raw.convert(lookup)?.embeddings.pop().unwrap_or_default();
    settings.aws = aws.deployments.pop().unwrap_or_default();
    let token = azure.deployments.pop().and_then(|auth| auth.azure_ad_token);
    let version = entry.litellm_params.api_version.as_deref();
    settings.row = row_options(&settings.defaults, version, token.as_ref())?;
    Ok((deployment, settings))
}

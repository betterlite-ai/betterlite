use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::Config;
use betterlite_core::mock::chat::response as mock_chat;
use betterlite_core::mock::embedding::response as mock_embedding;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::pool::{ClientChoice, ClientPool};
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicBases;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::bedrock_dispatch::runtime::chat_deployment_id;
use betterlite_provider::provider::Provider;
use betterlite_provider::self_hosted_dispatch::runtime::{MediaClient, MediaSource};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::strategy_dispatch::accepted::accepted;
use rand::rngs::StdRng;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use mock::mock_settings;
use uuid::Uuid;

use self::entry::{EntryInputs, EntrySections, resolve_entry};
use self::vertex_embedding::VertexEmbeddingSetupError;
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::state::azure_runtime;
use crate::state::shared::Shared;

// the error lives in server/error.rs to keep this file under the line limit; the re-export keeps the name here
pub(crate) use crate::server::error::ChatSetupError;

// a private store no reload reaches, so only tests build an executor this way
pub fn chat_executor(
    config: &Config,
    environment: &BTreeMap<String, String>,
    random: StdRng,
) -> Result<ChatExecutor, ChatSetupError> {
    chat_executor_over(
        config,
        environment,
        random,
        Arc::new(CatalogStore::bundled()),
    )
}

// reads certificate files, so it runs before the async runtime starts; the executor reads the live store it is given
pub fn chat_executor_over(
    config: &Config,
    environment: &BTreeMap<String, String>,
    random: StdRng,
    model_cost: Arc<CatalogStore>,
) -> Result<ChatExecutor, ChatSetupError> {
    accepted(strategy_from_config(
        config.router_settings.routing_strategy,
    ))?;
    let defaults = openai_defaults(config);
    // the model cost map lets a deployment without a provider prefix resolve like LiteLLM's, over one load of the store
    let snapshot = model_cost.load();
    let known_names = BTreeSet::new();
    // custom_llm_setup registers each custom_provider_map name, so my-provider/my-model resolves to that provider
    let custom_map = &config.sections.proxy_custom_dispatch.custom_provider_map;
    let custom_providers = custom_map
        .iter()
        .map(|item| item.provider.clone())
        .collect();
    let resolution = resolution_context(
        GlobalCredentials::from(config),
        &snapshot.catalog,
        environment,
        &known_names,
        &custom_providers,
    );
    let azure = Arc::new(azure_runtime::build(config));
    let mut deployments = chat_deployments(config, &defaults, &resolution, &azure)?;
    let mock = mock_settings(config, &mut deployments);
    Ok(ChatExecutor {
        vertex_dispatch_settings: config.sections.vertex_dispatch_settings(environment)?,
        // installed by the application builder once the process-wide credential state exists
        vertex_chat: None,
        client: outbound_client(config, environment, &deployments)?,
        deployments,
        // the model cost map is not loaded yet, so no model counts as a catalog model
        catalog: CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        },
        random: Mutex::new(random),
        clock: unix_seconds,
        next_id: Uuid::new_v4,
        mock,
        mock_chat,
        mock_embedding,
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
        model_cost,
    })
}

fn openai_defaults(config: &Config) -> OpenAiDefaults {
    let sdk = &config.sections.resource_sdk_settings;
    OpenAiDefaults {
        request_timeout: config.litellm_settings.request_timeout,
        api_bases: [&sdk.api_base, &sdk.openai_base_url, &sdk.openai_api_base]
            .into_iter()
            .flatten()
            .cloned()
            .collect(),
        api_keys: [&sdk.api_key, &sdk.openai_key, &sdk.openai_api_key]
            .into_iter()
            .flatten()
            .cloned()
            .collect(),
        organization: sdk
            .organization
            .clone()
            .or_else(|| sdk.openai_organization.clone()),
        global_drop_params: config.sections.drop_params.policy.global_drop_params,
    }
}

// the decisions client builds one per call from the same parts, so the recipe lives here once
pub(crate) fn resolution_context<'context>(
    globals: GlobalCredentials,
    catalog: &'context ModelCatalog,
    environment: &'context BTreeMap<String, String>,
    known_names: &'context BTreeSet<String>,
    custom_providers: &'context BTreeSet<String>,
) -> ResolutionContext<'context> {
    ResolutionContext {
        catalog,
        known_model_names: known_names,
        custom_providers,
        environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals,
    }
}

// each model_list entry resolves through the one per-entry function the router's chat target uses for its rows
fn chat_deployments(
    config: &Config,
    defaults: &OpenAiDefaults,
    resolution: &ResolutionContext<'_>,
    azure: &Arc<Composition>,
) -> Result<Vec<ChatDeployment>, ChatSetupError> {
    let bases = AnthropicBases::new(config);
    let inputs = EntryInputs {
        defaults,
        resolution,
        azure,
        bases: &bases,
        credentials: &config.sections.anthropic_credentials,
    };
    let mut resolved = Vec::new();
    for (index, deployment) in config.model_list.iter().enumerate() {
        let sections = EntrySections::of_config(config, index);
        let mut chat = resolve_entry(&inputs, deployment, sections)?;
        // the Bedrock id reads the AWS settings the sections keep at this entry's index
        if deployment.model_info.id.is_none()
            && matches!(
                Provider::from_deployment(&chat, azure),
                Ok(Provider::BedrockChat(_))
            )
        {
            chat.model_id = chat_deployment_id(config, index, &chat);
        }
        resolved.push(chat);
    }
    // the builder owns the only model-list zip; the pins fill the deployment seam by id
    vertex_embedding::apply_pins(&mut resolved, &config.sections.vertex_embedding_dispatch);
    Ok(resolved)
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl MediaSource for Shared {
    fn media_client(&self, config: &Config) -> MediaClient {
        MediaClient {
            client: Arc::new(self.client.clone()),
            urls: self
                .config_sync
                .runtime_overrides
                .user_urls(config, &self.environment),
        }
    }
}

fn chat_fetcher(
    config: &Config,
    client: &ProxiedClient,
    shared: &Shared,
) -> Result<Fetcher<SystemResolver>, VertexEmbeddingSetupError> {
    Fetcher::new(
        client.clone(),
        shared
            .config_sync
            .runtime_overrides
            .user_urls(config, &shared.environment),
        config.sections.image_url_download.max_download_size_mb,
        vertex_embedding::media_clock(),
    )
    .map_err(|source| VertexEmbeddingSetupError::Fetch { source })
}

fn outbound_client(
    config: &Config,
    environment: &BTreeMap<String, String>,
    deployments: &[ChatDeployment],
) -> Result<ProxiedClient, ChatSetupError> {
    let policy = Arc::new(ProxyPolicy::resolve(
        &config.litellm_settings.proxy_trust,
        environment,
    )?);
    // one entry for the default policy and one more for each deployment whose ssl_verify differs
    let capacity = deployments.len().saturating_add(1);
    let pool = ClientPool::new(capacity, TransportLimits::DEFAULT);
    let default_tls = TlsPolicy::resolve(config, environment, None)?;
    let network_mock = config.sections.openai_mock_transport.network_mock;
    let mut client = match pool.select(None, network_mock, &default_tls, &policy)? {
        ClientChoice::Supplied(client) | ClientChoice::Pooled(client) => client,
        ClientChoice::Mock => {
            let mut mocked = pool.client(&default_tls, &policy)?;
            mocked.network_mock = true;
            return Ok(mocked);
        }
    };
    let mut by_deployment = BTreeMap::new();
    let mut by_verification = BTreeMap::new();
    for (resolved, entry) in deployments.iter().zip(&config.model_list) {
        let verify = entry.litellm_params.ssl_verify;
        let tls = TlsPolicy::resolve(config, environment, verify)?;
        let outbound = pool.client(&tls, &policy)?;
        if let Some(setting) = verify {
            by_verification
                .entry(setting.to_string())
                .or_insert_with(|| outbound.clone());
        }
        by_deployment.insert(resolved.model_id.clone(), outbound);
    }
    // Keep the policies below the chat ID namespace, since even explicit IDs can collide.
    let policies = Arc::new(by_verification);
    for outbound in by_deployment.values_mut() {
        outbound.deployments = Arc::clone(&policies);
    }
    client.deployments = Arc::new(by_deployment);
    Ok(client)
}

fn selection_executor(chat: &ChatExecutor, deployments: Vec<ChatDeployment>) -> ChatExecutor {
    let mut client = chat.client.clone();
    if let Some(first) = chat.client.deployments.values().next() {
        client.deployments = Arc::clone(&first.deployments);
    }
    let rng = chat.random.lock().unwrap_or_else(PoisonError::into_inner);
    ChatExecutor {
        deployments,
        client,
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

mod anthropic_defaults;
pub(crate) mod entry;
pub mod legacy_providers;
mod mock;
pub(crate) mod provider_call;
mod tests;
pub mod vertex_embedding;
// regional_defaults/tests.rs lost its parent module when B10232 removed regional_defaults.rs; this reaches it so its tests compile
#[path = "chat_setup/regional_defaults/tests.rs"]
mod vertex_seam_tests;

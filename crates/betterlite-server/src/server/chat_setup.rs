use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_core::mock::chat::response as mock_chat;
use betterlite_core::mock::embedding::response as mock_embedding;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::pool::{ClientChoice, ClientPool, PoolError};
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_models::provider_defaults_a::policies::{ModelSets, ProviderPolicies};
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_provider::aiohttp_openai_dispatch::{DISPATCH_AIOHTTP_BASE, complete_url};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicBases;
use betterlite_provider::self_hosted_dispatch::runtime::{MediaClient, MediaSource};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_router::strategy_dispatch::accepted::accepted;
use rand::rngs::StdRng;
use secrecy::ExposeSecret as _;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

use mock::mock_settings;
use uuid::Uuid;

use self::entry::{EntryInputs, EntrySections, resolve_entry};
use self::vertex_embedding::VertexEmbeddingSetupError;
use crate::routes::anthropic_messages::gateway::bridge::clients::{
    install_stream_client, uses_httpx,
};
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
    let mut deployments = chat_deployments(config, environment, &model_cost)?;
    let mock = startup_mocks(config, &mut deployments);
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

// Supply the loaded ID so the mock builder does not recompute it from a subset of the parameters.
fn startup_mocks(config: &Config, deployments: &mut [ChatDeployment]) -> MockSettings {
    let mocks = &config.sections.mock_response;
    if !mocks.deployments.iter().any(Option::is_some) && !mocks.mock_timeouts.contains(&true) {
        return mock_settings(config, deployments);
    }
    let mut indexed = config.clone();
    for (row, deployment) in indexed.model_list.iter_mut().zip(deployments.iter()) {
        row.model_info.id = Some(deployment.model_id.clone());
    }
    mock_settings(&indexed, deployments)
}

pub(crate) fn custom_providers(config: &Config) -> BTreeSet<String> {
    config
        .sections
        .proxy_custom_dispatch
        .custom_provider_map
        .iter()
        .map(|item| item.provider.clone())
        .collect()
}

fn openai_defaults(config: &Config) -> OpenAiDefaults {
    let sdk = &config.sections.resource_sdk_settings;
    OpenAiDefaults {
        request_timeout: config.litellm_settings.request_timeout,
        api_bases: sdk.api_base.iter().cloned().collect(),
        api_keys: sdk.api_key.iter().chain(&sdk.openai_key).cloned().collect(),
        organization: sdk.organization.clone(),
        global_drop_params: config.sections.drop_params.policy.global_drop_params,
    }
}

// the decisions client builds one per call from the same parts, so the recipe lives here once
pub(crate) fn resolution_context<'context>(
    globals: GlobalCredentials,
    (catalog, models): (&'context ModelCatalog, Arc<ModelSets>),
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
        policies: ProviderPolicies::from(models),
        globals,
    }
}

// each model_list entry resolves through the one per-entry function the router's chat target uses for its rows
fn chat_deployments(
    config: &Config,
    environment: &BTreeMap<String, String>,
    model_cost: &CatalogStore,
) -> Result<Vec<ChatDeployment>, ChatSetupError> {
    let defaults = openai_defaults(config);
    // the model cost map lets a deployment without a provider prefix resolve like LiteLLM's, over one load of the store
    let snapshot = model_cost.load();
    let known_names = BTreeSet::new();
    let providers = custom_providers(config);
    let resolution = resolution_context(
        GlobalCredentials::from(config),
        (&snapshot.catalog, model_cost.model_sets(&snapshot)),
        environment,
        &known_names,
        &providers,
    );
    let azure = Arc::new(azure_runtime::build(config));
    let bases = AnthropicBases::new(config);
    let inputs = EntryInputs {
        defaults: &defaults,
        resolution: &resolution,
        azure: &azure,
        bases: &bases,
        credentials: &config.sections.anthropic_credentials,
    };
    let generated = generated_ids(config);
    let mut resolved = Vec::new();
    for (index, deployment) in config.model_list.iter().enumerate() {
        let sections = EntrySections::of_config(config, index);
        let mut row = Cow::Borrowed(deployment);
        if let Some(Some(id)) = generated.get(index) {
            row.to_mut().model_info.id = Some(id.clone());
        }
        resolved.push(resolve_entry(&inputs, &row, sections)?);
    }
    vertex_embedding::apply_pins(&mut resolved, &config.sections.vertex_embedding_dispatch);
    Ok(resolved)
}

// aiohttp shares the OpenAI base and key chain but has no organization or HTTPX Basic auth.
fn apply_aiohttp_defaults(
    resolved: &mut ChatDeployment,
    deployment: &ModelDeployment,
    defaults: &OpenAiDefaults,
    environment: &dyn EnvironmentLookup,
) -> Result<(), ChatSetupError> {
    let params = &deployment.litellm_params;
    let base = defaults
        .base(params.api_base.clone(), environment)
        .unwrap_or_else(|| DISPATCH_AIOHTTP_BASE.to_owned());
    resolved.endpoint =
        Url::parse(&complete_url(&base)).map_err(|source| ChatSetupError::AiohttpBase {
            model_name: resolved.model_group.clone(),
            source,
        })?;
    resolved.api_base = base;
    let own = params
        .api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty());
    resolved.api_key = defaults.key(own.cloned(), environment);
    Ok(())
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
        ClientChoice::Supplied(client) => return Ok(client),
        ClientChoice::Pooled(client) => client,
        ClientChoice::Mock => {
            let mut mocked = pool.client(&default_tls, &policy)?;
            mocked.network_mock = true;
            return Ok(mocked);
        }
    };
    let mut by_deployment = BTreeMap::new();
    let mut variants = BTreeMap::<_, BTreeMap<_, _>>::new();
    for (index, (resolved, entry)) in deployments.iter().zip(&config.model_list).enumerate() {
        let tls = TlsPolicy::resolve(config, environment, entry.litellm_params.ssl_verify)?;
        let pooled = pool.client(&tls, &policy)?;
        let rows = variants.entry(&resolved.model_id).or_default();
        rows.insert(index.to_string(), pooled.clone());
        by_deployment.insert(resolved.model_id.clone(), pooled);
    }
    for (id, rows) in variants.into_iter().filter(|(_, rows)| rows.len() > 1) {
        if let Some(last) = by_deployment.get_mut(id) {
            last.deployments = Arc::new(rows);
        }
    }
    if uses_httpx(&default_tls, config, environment)? {
        install_stream_client(&client, &default_tls, &mut by_deployment)
            .map_err(PoolError::from)?;
    }
    client.deployments = Arc::new(by_deployment);
    Ok(client)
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

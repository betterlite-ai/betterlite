mod cache;
mod deployment;
mod models;
pub mod plugins;
mod raw;
mod search;
pub(crate) mod tests;
mod value;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_cache::disk::Clock;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::operation::embedding::EmbeddingCall;
use betterlite_env::EnvError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::model_info::{RouterMetadata, SelfHostedLookups};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::{ProxyRouter, RouterSources};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::cache::{CacheAttachTargets, CacheRuntime, CacheRuntimeEnv};
use betterlite_server::state::shared::StrategiesSlot;
use betterlite_server_inference::routing_plugins::PluginResolveError;
use betterlite_server_ops::cache_settings_update::manager::CacheReinitError;
use betterlite_server_ops::deployment_checks::DeploymentCheckError;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use jiff::tz::TimeZoneDatabase;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, warn};

use self::plugins::BootPlugins;
use crate::db_object_sync::search_tools::error::SearchToolsError;

pub struct CacheBootInputs<'inputs> {
    pub vertex: Option<Arc<dyn EmbeddingCall>>,
    pub client: &'inputs ProxiedClient,
    pub config: &'inputs Config,
    pub secrets: &'inputs SecretLookup,
    pub references: &'inputs BTreeMap<String, String>,
    pub environment: &'inputs BTreeMap<String, String>,
    pub live_secrets: &'inputs LiveSecrets,
    pub usage_redis: Option<Arc<RedisCache>>,
    pub attach: CacheAttachTargets,
    pub wiring: Arc<RedisCacheWiring>,
    pub router: Arc<RouterHandle>,
    pub clock: Clock,
}

pub struct CacheBoot {
    pub strategies: StrategiesSlot,
    pub runtime: CacheRuntime,
    pub usage_redis: Option<Arc<RedisCache>>,
    pub cache_writes: Arc<CacheWriteTracker>,
}

pub struct RouterBootInputs<'inputs> {
    pub config: &'inputs mut Config,
    pub secrets: &'inputs SecretLookup,
    pub references: &'inputs BTreeMap<String, String>,
    pub environment: &'inputs BTreeMap<String, String>,
    pub timezones: &'inputs TimeZoneDatabase,
    pub client: &'inputs ProxiedClient,
    pub cache: &'inputs CacheBoot,
    pub handle: &'inputs RouterHandle,
    pub plugins: BootPlugins,
}

#[derive(Debug, Error)]
pub enum RouterBootError {
    #[error(transparent)]
    Cache(#[from] CacheReinitError),
    #[error(transparent)]
    Deployment(#[from] DeploymentCheckError),
    #[error(transparent)]
    Environment(#[from] EnvError),
    #[error(transparent)]
    SearchTools(#[from] SearchToolsError),
    #[error(transparent)]
    Secret(#[from] SecretLookupError),
    #[error(transparent)]
    Router(#[from] ProxyRouterError),
    #[error("litellm_settings must be an object")]
    LitellmSettingsShape,
    #[error("litellm_settings.cache_params must be an object")]
    CacheParamsShape,
    #[error("model_list must be a list")]
    ModelListShape,
    #[error("model_list[{index}] must be an object")]
    ModelEntryShape { index: usize },
    #[error(transparent)]
    RoutingPlugin(#[from] PluginResolveError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub async fn boot_cache(inputs: CacheBootInputs<'_>) -> Result<CacheBoot, RouterBootError> {
    let settings = raw::litellm_settings(inputs.config)?;
    let enabled = cache::flag(settings, cache::CACHE_KEY);
    let env = CacheRuntimeEnv {
        environment: inputs.environment.clone(),
        secrets: inputs.live_secrets.clone(),
        wiring: inputs.wiring,
        router: inputs.router,
        enable_redis_auth_cache: cache::flag(settings, cache::AUTH_CACHE_KEY),
        clock: inputs.clock,
    };
    let mut deps = env.semantic_deps(inputs.client.clone(), Some(inputs.config));
    deps.vertex = inputs.vertex;
    let runtime = CacheRuntime::new(inputs.usage_redis, inputs.attach, env, deps);
    if enabled {
        let params = cache::params(
            settings,
            inputs.secrets,
            inputs.references,
            inputs.environment,
        )
        .await?;
        let initialized = runtime.init_cache(&params)?;
        debug!(
            redis = initialized.is_some(),
            "response cache initialized at startup"
        );
    }
    if runtime.slot.get().is_some() {
        debug!("Set Cache on LiteLLM Proxy");
    }
    let cache_writes = Arc::new(CacheWriteTracker {
        tasks: TaskTracker::new(),
        cancellation: CancellationToken::new(),
    });
    Ok(CacheBoot {
        strategies: Arc::default(),
        usage_redis: runtime.usage_redis(),
        runtime,
        cache_writes,
    })
}

pub async fn boot_router(inputs: RouterBootInputs<'_>) -> Result<(), RouterBootError> {
    let RouterBootInputs {
        config,
        secrets,
        references,
        environment,
        timezones,
        client,
        cache,
        handle,
        plugins: resolved,
    } = inputs;
    let (entries, generated_ids) = models::run(config, secrets, references, timezones).await?;
    let search_tools = search::entries(config, secrets, references).await?;
    let cache_enabled = cache.runtime.slot.get().is_some();
    let construction = RouterConstruction::read(secrets, environment).await;
    config.sections.deployment_construction.ptu_cost_attribution =
        construction.ptu_cost_attribution;
    let mut parts = RouterParts::from_config(config, cache_enabled, construction);
    parts.entries = entries;
    parts.generated_ids = generated_ids;
    parts.search_tools = search_tools;
    parts.timezones = timezones.clone();
    let lookups = SelfHostedLookups {
        client: client.clone(),
        credentials: SelfHostedCredentials::from_config(config),
    };
    let custom = &config.sections.proxy_custom_dispatch.custom_provider_map;
    let sources = RouterSources {
        model_cost: handle.cost_store(),
        custom_providers: custom.iter().map(|item| item.provider.clone()).collect(),
    };
    let metadata = RouterMetadata::SelfHosted(Box::new(lookups));
    let mut router = ProxyRouter::build_over(parts, sources, metadata)?;
    attach_plugins(config, resolved, &mut router);
    install_router(handle, router, cache);
    Ok(())
}

fn install_router(handle: &RouterHandle, router: ProxyRouter, cache: &CacheBoot) {
    if !handle.install(router) {
        warn!("RouterHandle already holds a router; startup router was not installed");
    }
    if let Some(usage) = &cache.usage_redis
        && let Some(installed) = handle.get()
        && !installed.attach_redis(Arc::clone(usage))
    {
        debug!("router already had a Redis cache attached");
    }
}

// The startup plugins the router carries: routing plugins in order and each complexity router's own by its deployment id.
fn attach_plugins(config: &Config, resolved: BootPlugins, router: &mut ProxyRouter) {
    router.routing_plugins = resolved.router;
    for (entry, tier) in config.model_list.iter().zip(resolved.tiers) {
        if let (Some(id), Some(own)) = (&entry.model_info.id, tier) {
            router.tier_plugins.insert(id.clone(), own);
        }
    }
}

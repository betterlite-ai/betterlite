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
use betterlite_config::types::Config;
use betterlite_env::EnvError;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::cache::{CacheAttachTargets, CacheRuntime, CacheRuntimeEnv};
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
    pub config: &'inputs Config,
    pub secrets: &'inputs SecretLookup,
    pub environment: &'inputs BTreeMap<String, String>,
    pub usage_redis: Option<Arc<RedisCache>>,
    pub attach: CacheAttachTargets,
    pub wiring: Arc<RedisCacheWiring>,
    pub router: Arc<RouterHandle>,
    pub clock: Clock,
}

pub struct CacheBoot {
    pub runtime: CacheRuntime,
    pub usage_redis: Option<Arc<RedisCache>>,
    pub cache_writes: Arc<CacheWriteTracker>,
}

pub struct RouterBootInputs<'inputs> {
    pub config: &'inputs mut Config,
    pub secrets: &'inputs SecretLookup,
    pub environment: &'inputs BTreeMap<String, String>,
    pub timezones: &'inputs TimeZoneDatabase,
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

pub fn boot_cache(inputs: CacheBootInputs<'_>) -> Result<CacheBoot, RouterBootError> {
    let settings = raw::litellm_settings(inputs.config)?;
    let enabled = cache::flag(settings, cache::CACHE_KEY);
    let auth_cache = cache::flag(settings, cache::AUTH_CACHE_KEY);
    let runtime = CacheRuntime::new(
        inputs.usage_redis,
        inputs.attach,
        CacheRuntimeEnv {
            environment: inputs.environment.clone(),
            wiring: inputs.wiring,
            router: inputs.router,
            enable_redis_auth_cache: auth_cache,
            clock: inputs.clock,
        },
    );
    if enabled {
        let params = cache::params(settings, inputs.secrets, inputs.environment)?;
        let initialized = runtime.init_cache(&params)?;
        debug!(
            redis = initialized.is_some(),
            "response cache initialized at startup"
        );
    }
    if runtime.slot.get().is_some() {
        debug!("Set Cache on LiteLLM Proxy");
    }
    let usage_redis = runtime.usage_redis();
    let cache_writes = Arc::new(CacheWriteTracker {
        tasks: TaskTracker::new(),
        cancellation: CancellationToken::new(),
    });
    Ok(CacheBoot {
        runtime,
        usage_redis,
        cache_writes,
    })
}

pub fn boot_router(inputs: RouterBootInputs<'_>) -> Result<(), RouterBootError> {
    let RouterBootInputs {
        config,
        secrets,
        environment,
        timezones,
        cache,
        handle,
        plugins: resolved,
    } = inputs;
    let entries = models::run(config, secrets, environment, timezones)?;
    let search_tools = search::entries(config, secrets, environment)?;
    let cache_enabled = cache.runtime.slot.get().is_some();
    let mut parts = configured_parts(config, cache_enabled, secrets, &entries);
    parts.entries = entries;
    parts.search_tools = search_tools;
    parts.timezones = timezones.clone();
    let mut router = ProxyRouter::build(parts)?;
    router.routing_plugins = resolved.router;
    // keyed by the model id startup pinned on every complexity router deployment
    for (entry, tier) in config.model_list.iter().zip(resolved.tiers) {
        if let (Some(id), Some(own)) = (&entry.model_info.id, tier) {
            router.tier_plugins.insert(id.clone(), own);
        }
    }
    if !handle.install(router) {
        warn!("RouterHandle already holds a router; startup router was not installed");
    }
    if let Some(usage) = &cache.usage_redis
        && let Some(installed) = handle.get()
        && !installed.attach_redis(Arc::clone(usage))
    {
        debug!("router already had a Redis cache attached");
    }
    Ok(())
}

const PTU_FIELDS: [&str; 4] = [
    "ptu_count",
    "cost_per_ptu_per_hour",
    "ptu_effective_from",
    "ptu_effective_to",
];

// LiteLLM reads is_ptu_cost_attribution_enabled only for config deployments that declare PTU fields.
fn declares_ptu(entry: &ModelEntry) -> bool {
    let db_model = matches!(entry.model_info.get("db_model"), Some(Json::Bool(true)));
    let declared = PTU_FIELDS.iter().any(|field| {
        entry
            .model_info
            .get(*field)
            .is_some_and(|value| !matches!(value, Json::Null))
    });
    declared && !db_model
}

fn configured_parts(
    config: &Config,
    cache_enabled: bool,
    secrets: &SecretLookup,
    entries: &[ModelEntry],
) -> RouterParts {
    let environment_only = SecretLookup::environment_only();
    let lookup = if entries.iter().any(declares_ptu) {
        secrets
    } else {
        &environment_only
    };
    RouterParts::from_config(config, cache_enabled, lookup)
}

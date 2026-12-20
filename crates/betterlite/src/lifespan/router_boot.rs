mod cache;
mod deployment;
mod models;
pub mod plugins;
mod raw;
mod search;
pub(crate) mod tests;
mod value;

use std::collections::BTreeMap;
use std::panic;
use std::sync::Arc;
use std::thread;

use betterlite_cache::disk::Clock;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_env::EnvError;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::parts::{RouterParts, lay_deferred_info};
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
use tracing::dispatcher::{get_default, set_default};
use tracing::{Span, debug, warn};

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
    // Vault and CyberArk refuse a blocking send on a Tokio thread, so the secret reads run on a scoped thread that re-enters the caller's subscriber.
    let dispatch = get_default(Clone::clone);
    let span = Span::current();
    let reads = thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let _dispatch = set_default(&dispatch);
            span.in_scope(|| {
                let mut entries = models::run(config, secrets, environment, timezones)?;
                lay_deferred_info(config, secrets, &mut entries);
                let search_tools = search::entries(config, secrets, environment)?;
                let construction = RouterConstruction::read(secrets, environment);
                Ok::<_, RouterBootError>((entries, search_tools, construction))
            })
        });
        match worker.join() {
            Ok(reads) => reads,
            Err(payload) => panic::resume_unwind(payload),
        }
    });
    let (entries, search_tools, construction) = reads?;
    let cache_enabled = cache.runtime.slot.get().is_some();
    let mut parts = RouterParts::with_entries(config, cache_enabled, entries, construction);
    parts.drop_generated_ptu_ids(config);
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

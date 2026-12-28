pub mod params;

mod failure;
mod redis_reads;
mod reinit;
mod runtime;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};

use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::configuration::cache::Cache;
use betterlite_cache::disk::Clock as CacheClock;
use betterlite_cache::dual_cache::DualCache;
use betterlite_cache::handler::retrieve::ReplacedRead;
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_provider::embedding_rerank_providers::FamilySettings;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::discovery::{CatalogSnapshot, merged_model_info};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_ops::semantic_cache::tokenizer::selector;
use betterlite_server_ops::semantic_cache::{
    EmbeddingRouter, SemanticBackend, SemanticDeps, SystemClock,
};

use crate::cache_routes::live::LiveCache;
use crate::cache_settings_update::manager::CacheSettingsManager;
use crate::coord_redis_boot::attach::{ConfigCacheTarget, UsageCacheTarget};
use crate::proxy_router::handle::RouterHandle;
use crate::redis_cache_wiring::build::RedisCacheWiring;

// litellm.cache, the global /cache/settings replaces while requests read it, with the redis kwargs it was opened with
#[derive(Default)]
pub struct ResponseCacheSlot {
    pub(crate) held: RwLock<Option<LiveCache>>,
    semantic: RwLock<Option<Weak<SemanticBackend>>>,
    replaced: RwLock<Option<ReplacedCacheRead>>,
}

// the cache object a hook assigned async_get_cache on, and that read; weak, so neither outlives its owner
struct ReplacedCacheRead {
    cache: Weak<Cache>,
    read: Weak<dyn ReplacedRead>,
}

impl ResponseCacheSlot {
    // Reinitialization publishes both handles under the held lock.
    #[must_use]
    pub fn snapshot(&self) -> Option<(Arc<Cache>, Option<Arc<SemanticBackend>>)> {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let cache = Arc::clone(&held.as_ref()?.cache);
        let backend = self.semantic.read().unwrap_or_else(PoisonError::into_inner);
        Some((cache, backend.as_ref().and_then(Weak::upgrade)))
    }

    fn publish(&self, live: LiveCache, semantic: Option<Weak<SemanticBackend>>) {
        let mut held = self.held.write().unwrap_or_else(PoisonError::into_inner);
        *self
            .semantic
            .write()
            .unwrap_or_else(PoisonError::into_inner) = semantic;
        *held = Some(live);
    }

    #[must_use]
    pub fn get(&self) -> Option<Arc<Cache>> {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|live| Arc::clone(&live.cache))
    }

    // the /cache routes show vars(litellm.cache.cache), and the Cache keeps no redis kwargs of its own
    #[must_use]
    pub fn live(&self) -> Option<LiveCache> {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|live| LiveCache {
                cache: Arc::clone(&live.cache),
                redis: live.redis.clone(),
            })
    }

    // litellm.cache.async_get_cache = hook.async_get_cache on the cache held now; with no cache nothing is replaced
    pub fn replace_read(&self, read: Weak<dyn ReplacedRead>) {
        let Some(cache) = self.get() else {
            return;
        };
        let replaced = ReplacedCacheRead {
            cache: Arc::downgrade(&cache),
            read,
        };
        *self
            .replaced
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(replaced);
    }

    // the replaced read while that same cache object is the one read; a cache /cache/settings installs later reads its own way
    #[must_use]
    pub fn replaced_read(&self, cache: &Arc<Cache>) -> Option<Arc<dyn ReplacedRead>> {
        let held = self
            .replaced
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|entry| (Weak::clone(&entry.cache), Weak::clone(&entry.read)));
        let (patched, read) = held?;
        if !Weak::ptr_eq(&patched, &Arc::downgrade(cache)) {
            return None;
        }
        read.upgrade()
    }
}

// the cluster-wide config cache attach_usage_redis replaces, and whether it holds a Redis before that
pub trait ConfigCacheSlot: ConfigCacheTarget {
    fn has_redis(&self) -> bool;

    fn as_target(&self) -> &dyn ConfigCacheTarget;
}

impl<Memory: MemoryCacheOps> ConfigCacheSlot for DualCache<Memory> {
    fn has_redis(&self) -> bool {
        self.redis_cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn as_target(&self) -> &dyn ConfigCacheTarget {
        self
    }
}

// what B8377's attach_usage_redis takes, owned for as long as the response cache runtime lives; Send and Sync because CacheReinit is
pub struct CacheAttachTargets {
    pub spend_counter: Arc<dyn UsageCacheTarget + Send + Sync>,
    pub cli_sso: Arc<dyn UsageCacheTarget + Send + Sync>,
    pub config: Arc<dyn ConfigCacheSlot + Send + Sync>,
    pub auth: Arc<dyn UsageCacheTarget + Send + Sync>,
}

// every collaborator _init_cache reads besides the stored params
pub struct CacheRuntimeEnv {
    pub environment: BTreeMap<String, String>,
    // the Redis cache and its usage client read their REDIS_* names through the manager on every open
    pub secrets: LiveSecrets,
    pub wiring: Arc<RedisCacheWiring>,
    pub router: Arc<RouterHandle>,
    pub enable_redis_auth_cache: bool,
    pub clock: CacheClock,
}

impl EmbeddingRouter for RouterHandle {
    fn deployment(&self, model: &str) -> Option<DeploymentSpec> {
        let router = self.get()?;
        let catalog = router.catalog_snapshot();
        let queries = router.catalog_queries(&catalog);
        let mut row = queries
            .lookup
            .deployment_by_group_name(model)
            .ok()
            .flatten()?
            .clone();
        row.model_info = merged_model_info(
            &CatalogSnapshot { catalog: &catalog },
            &router.discovery,
            &row.model_info,
        );
        Some(row)
    }
}

impl CacheRuntimeEnv {
    #[must_use]
    pub fn semantic_deps(&self, client: ProxiedClient, config: Option<&Config>) -> SemanticDeps {
        SemanticDeps {
            signing_clock: Arc::new(SystemClock),
            runtimes: Arc::default(),
            tokens: Arc::default(),
            routing: Arc::default(),
            selector: selector(&client, config),
            sdk: config
                .map(|settings| settings.sections.resource_sdk_settings.clone())
                .unwrap_or_default(),
            family: config.map(|settings| FamilySettings {
                provider: settings.sections.embedding_provider_settings.clone(),
                host: settings.sections.embedding_host_settings.clone(),
                voyage: settings.sections.voyage_credentials.clone(),
            }),
            vertex: None,
            drop_params: config
                .is_some_and(|settings| settings.sections.drop_params.policy.global_drop_params),
            router: Arc::<RouterHandle>::clone(&self.router),
            factory: Arc::clone(&self.wiring.factory),
            cloud_target: None,
            env: self.environment.clone(),
            client,
        }
    }
}

pub struct ResponseCacheReinit {
    pub deps: SemanticDeps,
    pub slot: Arc<ResponseCacheSlot>,
    pub usage: Arc<Mutex<Option<Arc<RedisCache>>>>,
    pub redis_ttl: Arc<Mutex<Option<f64>>>,
    pub attach: CacheAttachTargets,
    pub env: CacheRuntimeEnv,
}

// ProxyConfig._init_cache's startup caller publishes the resolved coordination Redis; the database reload leaves it alone
#[derive(Clone)]
pub struct CacheRuntime {
    pub slot: Arc<ResponseCacheSlot>,
    pub reinit: Arc<ResponseCacheReinit>,
    pub settings: Arc<CacheSettingsManager>,
    pub usage: Arc<Mutex<Option<Arc<RedisCache>>>>,
}

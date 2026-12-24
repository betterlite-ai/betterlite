use std::sync::{Arc, PoisonError};

use betterlite_cache::configuration::cache::{Backend, Cache};
use betterlite_cache::configuration::callback_registration::CacheCallbacks;
use betterlite_cache::configuration::settings::{
    CacheDependencies, CacheSettings, DEFAULT_REDIS_MAJOR_VERSION, DEFAULT_REDIS_TTL_SECONDS,
};
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_redis::breaker_metrics::BreakerMetrics;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_router::redis_failure_policy::RedisFailurePolicy;
use betterlite_router::redis_failure_policy::gate::PolicyGate;
use num_traits::ToPrimitive as _;
use tokio::runtime::Handle;
use tokio::task::block_in_place;

use super::ResponseCacheReinit;
use super::failure::{build_failure, runtime_missing, wiring_failure};
use super::params::{ParsedParams, RedisTtlUpdate, parse, redis_ttl_update};
use crate::cache_routes::live::LiveCache;
use crate::cache_settings_update::manager::{CacheParams, CacheReinit, CacheReinitError};
use crate::coord_redis_boot::attach::{UsageAttach, UsageCaches, attach_usage_redis};
use crate::coord_redis_boot::build::build_from_env;
use crate::redis_cache_wiring::build::{RedisCacheRequest, RedisCacheWiring};
use crate::shared_ports::error::CacheParamError;

struct UsageRequest {
    overrides: RedisOverrides,
    namespace: Option<String>,
    redis_flush_size: Option<usize>,
}

// what _init_cache just published, read again when it resolves the coordination Redis
struct OpenedCache {
    class: &'static str,
    redis_backed: bool,
}

impl ResponseCacheReinit {
    // ProxyConfig._init_cache: build the response cache, then resolve the coordination Redis in LiteLLM's order
    pub(crate) fn init_cache_usage(
        &self,
        params: &CacheParams,
    ) -> Result<Option<Arc<RedisCache>>, CacheReinitError> {
        self.remember_redis_ttl(params)?;
        let handle = Handle::try_current().map_err(|_outside| runtime_missing())?;
        let parsed = parse(params).map_err(CacheReinitError::from)?;
        let redis_default_ttl = self.default_ttl(parsed.cache_type)?;
        let usage_request = UsageRequest {
            overrides: parsed.redis.clone(),
            namespace: parsed.namespace.clone(),
            redis_flush_size: parsed.redis_flush_size,
        };
        let settings = cache_settings(parsed, redis_default_ttl);
        let opened = self.open_cache(settings, &handle)?;
        let resolved = self.resolve_usage(&handle, &opened, redis_default_ttl, usage_request)?;
        self.announce_usage(resolved.as_ref());
        Ok(resolved)
    }

    // Cache(**params) with the backend B4299 opens; litellm.cache holds it before the coordination Redis resolves
    fn open_cache(
        &self,
        settings: CacheSettings,
        handle: &Handle,
    ) -> Result<OpenedCache, CacheReinitError> {
        let dependencies = self.dependencies();
        let redis = settings.redis.clone();
        let opened = block_in_place(|| {
            handle.block_on(Cache::open(
                settings,
                &mut CacheCallbacks::default(),
                &self.env.environment,
                &dependencies,
            ))
        });
        let cache = opened.map_err(|source| CacheReinitError::Init { source })?;
        let class = backend_class(&cache);
        let redis_backed = matches!(&cache.backend, Backend::Redis(_));
        // /cache/settings swaps litellm.cache under the requests already reading it
        *self
            .slot
            .held
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(LiveCache {
            cache: Arc::new(cache),
            redis,
        });
        Ok(OpenedCache {
            class,
            redis_backed,
        })
    }

    // the startup client wins; a Redis response cache gets the second client; anything else tries the REDIS_* environment
    fn resolve_usage(
        &self,
        handle: &Handle,
        opened: &OpenedCache,
        redis_default_ttl: i64,
        request: UsageRequest,
    ) -> Result<Option<Arc<RedisCache>>, CacheReinitError> {
        if let Some(current) = self.usage_redis() {
            return Ok(Some(current));
        }
        if opened.redis_backed {
            let client = self.usage_client(handle, request, redis_default_ttl)?;
            return Ok(Some(Arc::new(client)));
        }
        let built = block_in_place(|| {
            handle.block_on(build_from_env(&self.env.wiring, &self.env.environment))
        })
        .map_err(build_failure)?;
        if built.is_some() {
            let class = opened.class;
            tracing::info!(
                "Cache backend {class} is not a Redis KV cache; built a standalone Redis from REDIS_* environment variables for usage tracking, rate limiting, and cross-pod coordination."
            );
        }
        Ok(built.map(Arc::new))
    }

    // _init_cache's tail: a resolved client is attached, and only a missing pair logs the config cache line
    fn announce_usage(&self, resolved: Option<&Arc<RedisCache>>) {
        if let Some(usage) = resolved {
            self.attach_usage(usage);
        }
        if resolved.is_none() && !self.attach.config.has_redis() {
            tracing::info!(
                "litellm_config_cache: no Redis configured; cluster-wide cache sharing disabled."
            );
        }
    }

    fn default_ttl(&self, cache_type: LiteLlmCacheType) -> Result<i64, CacheReinitError> {
        match cache_type {
            LiteLlmCacheType::Redis => self.redis_default_ttl(),
            LiteLlmCacheType::Local
            | LiteLlmCacheType::RedisSemantic
            | LiteLlmCacheType::ValkeySemantic
            | LiteLlmCacheType::S3
            | LiteLlmCacheType::Disk
            | LiteLlmCacheType::QdrantSemantic
            | LiteLlmCacheType::AzureBlob
            | LiteLlmCacheType::Gcs => Ok(DEFAULT_REDIS_TTL_SECONDS),
        }
    }

    // the second client for a Redis response cache: the reuse store hands back the same pooled connection
    fn usage_client(
        &self,
        handle: &Handle,
        request: UsageRequest,
        default_ttl: i64,
    ) -> Result<RedisCache, CacheReinitError> {
        let wiring = RedisCacheWiring {
            factory: Arc::clone(&self.env.wiring.factory),
            store: Arc::clone(&self.env.wiring.store),
            hooks: Arc::clone(&self.env.wiring.hooks),
            policy: self.env.wiring.policy,
            clock: Arc::clone(&self.env.wiring.clock),
            default_ttl,
            default_major_version: DEFAULT_REDIS_MAJOR_VERSION,
        };
        let built = block_in_place(|| {
            handle.block_on(wiring.build(
                RedisCacheRequest {
                    overrides: request.overrides,
                    family: RedisCacheFamily::Standalone,
                    namespace: request.namespace,
                    redis_flush_size: request.redis_flush_size,
                },
                &self.env.environment,
            ))
        });
        built.map_err(wiring_failure)
    }

    fn dependencies(&self) -> CacheDependencies {
        let gate = Arc::new(PolicyGate::new(
            RedisFailurePolicy::new(self.env.wiring.policy, BreakerMetrics::new(None)),
            Arc::clone(&self.env.wiring.clock),
        ));
        CacheDependencies {
            clock: Arc::clone(&self.env.clock),
            redis_factory: Arc::clone(&self.env.wiring.factory),
            redis_store: Arc::clone(&self.env.wiring.store),
            redis_hooks: Arc::clone(&self.env.wiring.hooks),
            redis_gate: gate,
        }
    }

    fn attach_usage(&self, redis: &Arc<RedisCache>) {
        attach_usage_redis(
            redis,
            self.env.enable_redis_auth_cache,
            &UsageAttach {
                caches: UsageCaches {
                    spend_counter: self.attach.spend_counter.as_ref(),
                    cli_sso: self.attach.cli_sso.as_ref(),
                    config: self.attach.config.as_target(),
                    auth: self.attach.auth.as_ref(),
                },
                default_redis_ttl: self.redis_ttl_value(),
            },
        );
    }

    fn usage_redis(&self) -> Option<Arc<RedisCache>> {
        self.usage
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn redis_ttl_value(&self) -> Option<f64> {
        *self
            .redis_ttl
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    // litellm.default_redis_ttl is set before Cache(**params) runs, so a failed construction leaves it changed
    fn remember_redis_ttl(&self, params: &CacheParams) -> Result<(), CacheParamError> {
        let update = match redis_ttl_update(params)? {
            RedisTtlUpdate::Absent => return Ok(()),
            RedisTtlUpdate::Cleared => None,
            RedisTtlUpdate::Set(seconds) => Some(seconds),
        };
        *self
            .redis_ttl
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = update;
        Ok(())
    }

    fn redis_default_ttl(&self) -> Result<i64, CacheReinitError> {
        let Some(seconds) = self.redis_ttl_value() else {
            return Ok(DEFAULT_REDIS_TTL_SECONDS);
        };
        seconds
            .trunc()
            .to_i64()
            .ok_or(CacheParamError::OutOfRange {
                name: "default_redis_ttl",
            })
            .map_err(CacheReinitError::from)
    }
}

// the Cache(**params) named parameters B4299 opens, with LiteLLM's defaults already applied
fn cache_settings(parsed: ParsedParams, redis_default_ttl: i64) -> CacheSettings {
    CacheSettings {
        cache_type: parsed.cache_type,
        mode: parsed.mode,
        namespace: parsed.namespace,
        ttl: parsed.ttl,
        default_in_memory_ttl: parsed.default_in_memory_ttl,
        default_in_redis_ttl: parsed.default_in_redis_ttl,
        supported_call_types: parsed.supported_call_types,
        semantic_cache_scope: parsed.semantic_cache_scope,
        redis: parsed.redis,
        redis_flush_size: parsed.redis_flush_size,
        redis_default_ttl,
        redis_default_major_version: DEFAULT_REDIS_MAJOR_VERSION,
        disk_cache_dir: parsed.disk_cache_dir,
        backend: None,
    }
}

// Python's type(cache_backend).__name__ for the log line _init_cache writes
const fn backend_class(cache: &Cache) -> &'static str {
    match &cache.backend {
        Backend::Memory(_) => "InMemoryCache",
        Backend::Redis(_) => "RedisCache",
        Backend::Disk(_) => "DiskCache",
        Backend::Injected(_) => "CacheBackend",
    }
}

impl CacheReinit for ResponseCacheReinit {
    fn init_cache(&self, params: &CacheParams) -> Result<(), CacheReinitError> {
        self.init_cache_usage(params).map(drop)
    }

    fn switch_on_response_caching(&self) {
        if self.slot.get().is_some()
            && let Some(router) = self.env.router.get()
        {
            router.enable_cache_responses();
        }
    }
}

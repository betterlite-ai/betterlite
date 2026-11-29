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
use super::params::{ParsedParams, parse};
use crate::cache_settings_update::manager::{CacheParams, CacheReinit, CacheReinitError};
use crate::coord_redis_boot::attach::{UsageAttach, UsageCaches, attach_usage_redis};
use crate::coord_redis_boot::build::build_from_env;
use crate::redis_cache_wiring::build::{
    RedisCacheRequest, RedisCacheWiring, RedisCacheWiringError,
};
use crate::shared_ports::error::CacheParamError;

struct UsageRequest {
    overrides: RedisOverrides,
    namespace: Option<String>,
    redis_flush_size: Option<usize>,
}

impl ResponseCacheReinit {
    // ProxyConfig._init_cache: build the response cache, then resolve the coordination Redis in LiteLLM's order
    pub(crate) fn init_cache_usage(
        &self,
        params: &CacheParams,
    ) -> Result<Option<Arc<RedisCache>>, CacheReinitError> {
        let handle = Handle::try_current().map_err(|_outside| runtime_missing())?;
        let ParsedParams {
            cache_type,
            mode,
            namespace,
            ttl,
            default_in_memory_ttl,
            default_in_redis_ttl,
            default_redis_ttl,
            supported_call_types,
            semantic_cache_scope,
            redis_flush_size,
            disk_cache_dir,
            redis,
        } = parse(params).map_err(CacheReinitError::from)?;
        self.remember_redis_ttl(default_redis_ttl);
        let redis_default_ttl = match cache_type {
            LiteLlmCacheType::Redis => self.redis_default_ttl()?,
            LiteLlmCacheType::Local
            | LiteLlmCacheType::RedisSemantic
            | LiteLlmCacheType::ValkeySemantic
            | LiteLlmCacheType::S3
            | LiteLlmCacheType::Disk
            | LiteLlmCacheType::QdrantSemantic
            | LiteLlmCacheType::AzureBlob
            | LiteLlmCacheType::Gcs => DEFAULT_REDIS_TTL_SECONDS,
        };
        let usage_request = UsageRequest {
            overrides: redis.clone(),
            namespace: namespace.clone(),
            redis_flush_size,
        };
        let settings = CacheSettings {
            cache_type,
            mode,
            namespace,
            ttl,
            default_in_memory_ttl,
            default_in_redis_ttl,
            supported_call_types,
            semantic_cache_scope,
            redis,
            redis_flush_size,
            redis_default_ttl,
            redis_default_major_version: DEFAULT_REDIS_MAJOR_VERSION,
            disk_cache_dir,
            backend: None,
        };
        let dependencies = self.dependencies();
        let opened = block_in_place(|| {
            handle.block_on(Cache::open(
                settings,
                &mut CacheCallbacks::default(),
                &self.env.environment,
                &dependencies,
            ))
        });
        let cache = opened.map_err(|source| CacheReinitError::Init { source })?;
        let backend = backend_class(&cache);
        let redis_backed = matches!(&cache.backend, Backend::Redis(_));
        *self
            .slot
            .held
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(cache));
        let resolved = if let Some(current) = self.usage_redis() {
            Some(current)
        } else if redis_backed {
            Some(Arc::new(self.usage_client(
                handle,
                usage_request,
                redis_default_ttl,
            )?))
        } else {
            let built = block_in_place(|| {
                handle.block_on(build_from_env(&self.env.wiring, &self.env.environment))
            })
            .map_err(build_failure)?;
            if built.is_some() {
                tracing::info!(
                    "Cache backend {backend} is not a Redis KV cache; built a standalone Redis from REDIS_* environment variables for usage tracking, rate limiting, and cross-pod coordination."
                );
            }
            built.map(Arc::new)
        };
        if let Some(redis) = &resolved {
            self.attach_usage(redis);
        } else if !self.attach.config.has_redis() {
            tracing::info!(
                "litellm_config_cache: no Redis configured; cluster-wide cache sharing disabled."
            );
        }
        Ok(resolved)
    }

    // the second client for a Redis response cache: the reuse store hands back the same pooled connection
    fn usage_client(
        &self,
        handle: Handle,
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
    fn remember_redis_ttl(&self, value: Option<f64>) {
        if let Some(seconds) = value {
            *self
                .redis_ttl
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(seconds);
        }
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

// Python's type(cache_backend).__name__ for the log line _init_cache writes
fn backend_class(cache: &Cache) -> &'static str {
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

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_cache::configuration::settings::{CacheSettings, DEFAULT_REDIS_MAJOR_VERSION};
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::settings::{ClientKind, RedisOverrides};
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use betterlite_redis::redis_connection_settings::secret_reads::read_through_manager;
use tokio::runtime::Handle;
use tokio::task::block_in_place;

use super::ResponseCacheReinit;
use super::failure::{settings_failure, wiring_failure};
use crate::cache_settings_update::manager::CacheReinitError;
use crate::redis_cache_wiring::build::{RedisCacheRequest, RedisCacheWiring};

pub(super) struct UsageRequest {
    pub(super) overrides: RedisOverrides,
    pub(super) namespace: Option<String>,
    pub(super) redis_flush_size: Option<usize>,
}

impl ResponseCacheReinit {
    // RedisCache builds its client through get_secret, so only a Redis cache opens over the manager's answers
    pub(super) async fn open_environment(
        &self,
        settings: &CacheSettings,
    ) -> Result<Cow<'_, BTreeMap<String, String>>, RedisSettingsError> {
        match settings.cache_type {
            LiteLlmCacheType::Redis => self
                .redis_environment(&settings.redis)
                .await
                .map(Cow::Owned),
            LiteLlmCacheType::Local
            | LiteLlmCacheType::RedisSemantic
            | LiteLlmCacheType::ValkeySemantic
            | LiteLlmCacheType::S3
            | LiteLlmCacheType::Disk
            | LiteLlmCacheType::QdrantSemantic
            | LiteLlmCacheType::AzureBlob
            | LiteLlmCacheType::Gcs => Ok(Cow::Borrowed(&self.env.environment)),
        }
    }

    // the second client for a Redis response cache: the reuse store hands back the same pooled connection
    pub(super) fn usage_client(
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
        block_in_place(|| {
            handle.block_on(async {
                let environment = self
                    .redis_environment(&request.overrides)
                    .await
                    .map_err(settings_failure)?;
                let built = wiring
                    .build(
                        RedisCacheRequest {
                            overrides: request.overrides,
                            family: RedisCacheFamily::Standalone,
                            namespace: request.namespace,
                            redis_flush_size: request.redis_flush_size,
                        },
                        &environment,
                    )
                    .await;
                built.map_err(wiring_failure)
            })
        })
    }

    // the replay runs the resolve the Redis client runs, so the manager is asked for the names that resolve reaches
    async fn redis_environment(
        &self,
        overrides: &RedisOverrides,
    ) -> Result<BTreeMap<String, String>, RedisSettingsError> {
        let (environment, _replayed) = read_through_manager(&self.env.secrets, |probe| {
            resolve_redis_kwargs(overrides.clone(), ClientKind::Async, probe)
        })
        .await?;
        Ok(environment)
    }
}

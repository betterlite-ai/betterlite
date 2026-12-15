use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_service_events::sink::TracingSink;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::redis_failure_policy::Settings as RedisFailureSettings;
use betterlite_router::routing_state_store::BreakerClock;
use betterlite_server_ops::coord_redis_boot::attach::{
    ConfigCacheTarget, UsageAttach, UsageCacheTarget, UsageCaches,
};
use betterlite_server_ops::coord_redis_boot::settings::CoordinationRedisBlock;
use betterlite_server_ops::coordination_redis_settings::store::{
    DatabaseGeneralSettingsStore, persisted_settings,
};
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use betterlite_server_ops::redis_cache_wiring::hooks::ServiceEventHooks;
use uuid::Uuid;

use super::DatabaseStepError;
use crate::deployment_sync::ports::DatabaseHandle;

pub(super) struct NoRedisTarget;

impl UsageCacheTarget for NoRedisTarget {
    fn attach_redis(&self, _redis: Arc<RedisCache>, _default_ttl: Option<f64>) {}
}

impl ConfigCacheTarget for NoRedisTarget {
    fn replace_redis(&self, _redis: Arc<RedisCache>) {}
}

pub(super) async fn persisted_redis_block(
    handle: &DatabaseHandle,
) -> Option<CoordinationRedisBlock> {
    let availability = Availability {
        reader_unavailable: AtomicBool::new(
            handle
                .availability
                .reader_unavailable
                .load(Ordering::Relaxed),
        ),
        writer_unavailable: AtomicBool::new(
            handle
                .availability
                .writer_unavailable
                .load(Ordering::Relaxed),
        ),
    };
    let settings = DatabaseGeneralSettingsStore {
        store: Arc::clone(&handle.store),
        availability,
    };
    match persisted_settings(Some(&settings)).await {
        Ok(Some(value)) => Some(CoordinationRedisBlock { value }),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!("Could not read coordination_redis from the database: {error}");
            None
        }
    }
}

pub(super) fn build_wiring(
    config: &Config,
    factory: Arc<LiveClientFactory>,
) -> Result<RedisCacheWiring, DatabaseStepError> {
    let hooks = ServiceEventHooks::start(
        Arc::new(TracingSink),
        Arc::new(SystemClock),
        Arc::new(|| Uuid::new_v4().to_string()),
    )
    .map_err(|source| DatabaseStepError::RedisHooks {
        source: Box::new(source),
    })?;
    let started = Instant::now();
    let clock: BreakerClock = Arc::new(move || started.elapsed());
    Ok(RedisCacheWiring {
        factory,
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(hooks),
        policy: RedisFailureSettings::from(&config.sections.redis_failure_policy),
        clock,
        default_ttl: config.sections.redis_cache.default_ttl,
        default_major_version: config
            .sections
            .redis_cache_primitives
            .default_redis_major_version,
    })
}

pub(super) const fn usage_attach<'call>(
    usage: &'call dyn UsageCacheTarget,
    config: &'call dyn ConfigCacheTarget,
) -> UsageAttach<'call> {
    UsageAttach {
        caches: UsageCaches {
            spend_counter: usage,
            cli_sso: usage,
            config,
            auth: usage,
        },
        default_redis_ttl: None,
    }
}

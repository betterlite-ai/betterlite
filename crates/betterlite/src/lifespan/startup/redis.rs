use std::sync::Arc;
use std::time::Instant;

use betterlite_config::types::Config;
use betterlite_logging::logging_service_events::clock::SystemClock as EventSystemClock;
use betterlite_logging::logging_service_events::sink::TracingSink;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use tracing::debug;
use uuid::Uuid;

use super::Runner;
use super::shared::Shared;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::error::LifespanError;
use crate::lifespan::ports::UsageRedisInputs;
use crate::lifespan::router_boot::CacheBoot;
use crate::startup_checks::database_steps::{
    DatabaseStepError, RedisWiringInputs, build_redis_wiring,
};
use crate::startup_checks::presence::RedisPresence;
use crate::startup_checks::transaction_buffer;

pub(super) struct RedisSelection {
    pub(super) usage: Option<Arc<RedisCache>>,
    pub(super) buffer: Option<Arc<RedisCache>>,
}

impl RedisSelection {
    pub(super) const fn usage_presence(&self) -> RedisPresence {
        if self.usage.is_some() {
            RedisPresence::Present
        } else {
            RedisPresence::Absent
        }
    }

    pub(super) const fn buffer_presence(&self) -> RedisPresence {
        if self.buffer.is_some() {
            RedisPresence::Present
        } else {
            RedisPresence::Absent
        }
    }
}

pub(super) struct Selecting<'run> {
    pub(super) coordination: &'run CoordinationGeneralSettings,
    pub(super) database: Option<&'run DatabaseHandle>,
    pub(super) shared: &'run Shared,
    pub(super) cache: &'run CacheBoot,
}

// proxy_startup_event L1400-L1420: the coordination Redis, the buffer fallback, then startup logging over the buffer client
pub(super) async fn select_redis(
    runner: &Runner<'_>,
    selecting: Selecting<'_>,
) -> Result<RedisSelection, LifespanError> {
    let startup = runner.inputs.startup.as_ref();
    let (config, env) = (&runner.inputs.config, &runner.inputs.environment);
    let shared = selecting.shared;
    let usage = startup
        .select_usage_redis(UsageRedisInputs {
            db: selecting.database,
            config,
            env,
            lookup: shared.secrets.as_ref(),
            previous: selecting.cache.usage_redis.as_ref(),
            targets: Some(&selecting.cache.runtime.reinit.attach),
            factory: &shared.redis_factory,
        })
        .await?;
    if let Some(redis) = &usage
        && let Some(router) = shared.router.get()
        && !router.attach_redis(Arc::clone(redis))
    {
        debug!("router already had a Redis cache attached");
    }
    let buffer = if usage.is_some() {
        usage.as_ref().map(Arc::clone)
    } else if transaction_buffer::wants_buffer_redis(selecting.coordination) {
        startup
            .build_buffer_redis(None, config, env, &shared.redis_factory)
            .await?
    } else {
        None
    };
    let router = Arc::clone(&shared.router);
    let logging = shared.proxy_logging.as_ref();
    startup
        .startup_event(logging, router, buffer.as_ref().map(Arc::clone))
        .await?;
    Ok(RedisSelection { usage, buffer })
}

pub(crate) fn redis_wiring(
    config: &Config,
    factory: Arc<LiveClientFactory>,
) -> Result<RedisCacheWiring, DatabaseStepError> {
    let anchor = Instant::now();
    let inputs = RedisWiringInputs {
        factory,
        sink: Arc::new(TracingSink),
        success_clock: Arc::new(EventSystemClock),
        call_ids: Arc::new(|| Uuid::new_v4().to_string()),
        breaker_clock: Arc::new(move || anchor.elapsed()),
    };
    build_redis_wiring(config, inputs)
}

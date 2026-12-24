use std::sync::Arc;
use std::time::Instant;

use betterlite_config::collector::TracebackPolicy;
use betterlite_config::types::Config;
use betterlite_logging::logging_service_events::clock::SystemClock as EventSystemClock;
use betterlite_logging::logging_service_events::sink::TracingSink;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use tokio::sync::watch;
use uuid::Uuid;

use super::Runner;
use super::first::First;
use super::model_sync::leases::{SpendLeases, spend_leases};
use super::shared::Shared;
use super::spend::{SpendInstall, install_spend_runtime};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::error::{LifespanError, StepError};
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
    pub(super) leases: Arc<SpendLeases>,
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
    pub(super) first: &'run First,
    pub(super) chat: &'run ChatExecutor,
    // SyncValues' one traceback channel, which the install sends the startup policy into
    pub(super) tracebacks: &'run watch::Sender<TracebackPolicy>,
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
    // a router whose response cache already holds a Redis keeps it
    if let Some(redis) = &usage
        && let Some(router) = shared.router.get()
    {
        let _kept = router.attach_redis(Arc::clone(redis));
    }
    let buffer = buffer_redis(runner, &selecting, usage.as_ref()).await?;
    let router = Arc::clone(&shared.router);
    let logging = shared.proxy_logging.as_ref();
    startup
        .startup_event(logging, router, buffer.as_ref().map(Arc::clone))
        .await?;
    // update_values hands the startup Redis to the writer's one lock manager, so the jobs lock over the same client
    let made = spend_leases(buffer.as_ref().map(Arc::clone), env)
        .map_err(|source| StepError::new("spend_leases", source))?;
    let selection = RedisSelection {
        usage,
        buffer,
        leases: Arc::new(made),
    };
    // DBSpendUpdateWriter takes the same Redis and lock manager, before runtime() registers the spend jobs
    install_spend_runtime(&SpendInstall {
        runner,
        selecting: &selecting,
        redis: &selection,
    })
    .await
    .map_err(|source| StepError::new("spend_runtime", source))?;
    Ok(selection)
}

// use_redis_transaction_buffer falls back to a standalone Redis only when the usage cache is not Redis
async fn buffer_redis(
    runner: &Runner<'_>,
    selecting: &Selecting<'_>,
    usage: Option<&Arc<RedisCache>>,
) -> Result<Option<Arc<RedisCache>>, LifespanError> {
    if let Some(redis) = usage {
        return Ok(Some(Arc::clone(redis)));
    }
    if !transaction_buffer::wants_buffer_redis(selecting.coordination) {
        return Ok(None);
    }
    let (config, env) = (&runner.inputs.config, &runner.inputs.environment);
    let factory = &selecting.shared.redis_factory;
    let startup = runner.inputs.startup.as_ref();
    Ok(startup
        .build_buffer_redis(None, config, env, factory)
        .await?)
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

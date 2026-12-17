use std::sync::Arc;

use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::shared_ports::cache::CacheAttachTargets;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;

use super::Runner;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::error::LifespanError;
use crate::lifespan::ports::UsageRedisInputs;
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

pub(super) async fn select_redis(
    runner: &Runner<'_>,
    coordination: &CoordinationGeneralSettings,
    database: Option<&DatabaseHandle>,
    lookup: &SecretLookup,
    factory: &Arc<LiveClientFactory>,
    logging: &betterlite_server::proxy_logging::state::ProxyLogging,
    router: Arc<betterlite_server::proxy_router::handle::RouterHandle>,
    targets: &CacheAttachTargets,
) -> Result<RedisSelection, LifespanError> {
    let startup = runner.inputs.startup.as_ref();
    let config = &runner.inputs.config;
    let env = &runner.inputs.environment;
    let usage = startup
        .select_usage_redis(UsageRedisInputs {
            db: database,
            config,
            env,
            lookup,
            previous: None,
            targets: Some(targets),
            factory,
        })
        .await?;
    startup
        .startup_event(logging, router, usage.as_ref().map(Arc::clone))
        .await?;
    let buffer = if usage.is_some() {
        usage.as_ref().map(Arc::clone)
    } else if transaction_buffer::wants_buffer_redis(coordination) {
        startup
            .build_buffer_redis(usage.as_ref(), config, env, factory)
            .await?
    } else {
        None
    };
    Ok(RedisSelection { usage, buffer })
}

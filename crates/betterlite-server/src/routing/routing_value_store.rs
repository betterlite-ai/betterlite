mod tests;

use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use betterlite_config::sections::routing_state_store::environment::collect_environment;
use betterlite_config::types::Config;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::settings::ClientKind;
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use betterlite_redis::redis_connection_settings::secret_reads::read_through_manager;
use betterlite_router::redis_failure_policy::Settings as BreakerSettings;
use betterlite_router::routing_state_store::Settings as SharedSettings;
use betterlite_router::routing_state_store::error::StateStoreError;
use betterlite_router::routing_state_store::{RedisSettings, RoutingStateStore};
use betterlite_router::routing_value_store::Clock;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

// the Router builds its Redis through get_secret during load_config, so the stores' REDIS_* map comes from the manager; a section shared_settings refuses is logged when a store opens
pub async fn apply_store_environment(
    config: &mut Config,
    secrets: &LiveSecrets,
) -> Result<(), RedisSettingsError> {
    let Ok(redis) = RedisSettings::try_from(&config.sections.routing_state_store) else {
        return Ok(());
    };
    let (copy, _replayed) = read_through_manager(secrets, |probe| {
        resolve_redis_kwargs(redis.overrides(), ClientKind::Async, probe)
    })
    .await?;
    config.sections.routing_state_store.redis_environment = collect_environment(&copy);
    Ok(())
}

// router_settings.redis_url or redis_host and redis_port: a config naming neither keeps no shared tier
pub fn shared_settings(config: &Config, unreadable_message: &str) -> Option<SharedSettings> {
    match RedisSettings::try_from(&config.sections.routing_state_store) {
        Ok(redis) => Some(SharedSettings {
            redis,
            breaker: BreakerSettings::from(&config.sections.redis_failure_policy),
        }),
        Err(StateStoreError::NotConfigured) => None,
        Err(error) => {
            tracing::error!(%error, "{unreadable_message}");
            None
        }
    }
}

// a shared store that cannot be built leaves the caller's own tier alone, as a router without Redis keeps it
pub fn shared_store(
    config: &Config,
    unreadable_message: &str,
    build_failed_message: &str,
) -> Option<RoutingStateStore> {
    let settings = shared_settings(config, unreadable_message)?;
    let opened = Instant::now();
    match RoutingStateStore::new(&settings, Arc::new(move || opened.elapsed())) {
        Ok(store) => Some(store),
        Err(error) => {
            tracing::error!(%error, "{build_failed_message}");
            None
        }
    }
}

// the local tier's ttl counts from wall time, while the breaker measures the time since it opened
#[must_use]
pub fn wall_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |since| since.as_secs_f64())
    })
}

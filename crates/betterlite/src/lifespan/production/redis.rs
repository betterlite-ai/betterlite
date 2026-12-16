use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use betterlite_config::types::Config;
use betterlite_logging::logging_service_events::clock::SystemClock as EventSystemClock;
use betterlite_logging::logging_service_events::sink::TracingSink;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::shared_ports::cache::CacheAttachTargets;
use betterlite_server_ops::coord_redis_boot::attach::{
    ConfigCacheTarget, UsageAttach, UsageCacheTarget, UsageCaches,
    attach_usage_redis as attach_to_caches,
};
use betterlite_server_ops::coord_redis_boot::env_refs::{CoordSecretLookup, ResolveContext};
use betterlite_server_ops::coord_redis_boot::init::{
    AdminPing, init_env_fallback, init_from_config,
};
use betterlite_server_ops::coord_redis_boot::settings::CoordinationRedisSettings;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use serde_json::Number;
use thiserror::Error;
use uuid::Uuid;

use super::config_json;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::{Db, Env, StepError, StepResult};
use crate::startup_checks::database_steps::{
    self, DatabaseStepError, RedisWiringInputs, build_redis_wiring,
};

#[derive(Default)]
struct MissingTargetsProbe {
    attached: AtomicBool,
}

impl MissingTargetsProbe {
    fn record(&self) {
        self.attached.store(true, Ordering::SeqCst);
    }

    fn attached(&self) -> bool {
        self.attached.load(Ordering::SeqCst)
    }
}

impl UsageCacheTarget for MissingTargetsProbe {
    fn attach_redis(&self, _redis: Arc<RedisCache>, _default_ttl: Option<f64>) {
        self.record();
    }
}

impl ConfigCacheTarget for MissingTargetsProbe {
    fn replace_redis(&self, _redis: Arc<RedisCache>) {
        self.record();
    }
}

#[derive(Debug, Error)]
#[error("the usage Redis was selected but no cache attachment targets were installed")]
struct MissingCacheTargets;

pub(super) async fn attach_usage_redis(
    db: Option<Db<'_>>,
    cfg: &Config,
    env: &Env,
    lookup: &SecretLookup,
    previous: Option<&Arc<RedisCache>>,
    targets: Option<&CacheAttachTargets>,
) -> StepResult<Option<Arc<RedisCache>>> {
    let settings = CoordinationRedisSettings::from_config(&config_json(&cfg.document.values))
        .map_err(|error| StepError::new("select_usage_redis", error))?;
    let wiring = redis_wiring(cfg).map_err(|error| StepError::new("select_usage_redis", error))?;
    let owned = Arc::new(lookup.clone());
    let secrets: &dyn CoordSecretLookup = &owned;
    let context = ResolveContext { secrets, env };
    let default_redis_ttl = Number::from(cfg.sections.redis_cache.default_ttl).as_f64();
    let probe = MissingTargetsProbe::default();
    let attach = match targets {
        Some(targets) => UsageAttach {
            caches: UsageCaches {
                spend_counter: targets.spend_counter.as_ref(),
                cli_sso: targets.cli_sso.as_ref(),
                config: targets.config.as_target(),
                auth: targets.auth.as_ref(),
            },
            default_redis_ttl,
        },
        None => UsageAttach {
            caches: UsageCaches {
                spend_counter: &probe,
                cli_sso: &probe,
                config: &probe,
                auth: &probe,
            },
            default_redis_ttl,
        },
    };
    let enable_auth = settings.litellm_settings.enable_redis_auth_cache == Some(true);
    let configured = init_from_config(&settings, &context, &wiring, &attach)
        .await
        .map_err(|error| StepError::new("select_usage_redis", error))?;
    let mut selected = match configured {
        Some(redis) => Some(redis),
        None => match previous {
            Some(redis) => {
                attach_to_caches(redis, enable_auth, &attach);
                Some(Arc::clone(redis))
            }
            None => {
                init_env_fallback(
                    &settings.litellm_settings,
                    &wiring,
                    env,
                    &AdminPing,
                    &attach,
                )
                .await
            }
        },
    };
    if let Some(handle) = db {
        let persisted = database_steps::select_usage_redis(
            Some(DatabaseHandle::client(handle)),
            cfg,
            &context,
            &wiring,
            &attach,
        )
        .await
        .map_err(|error| StepError::new("select_usage_redis", error))?;
        if persisted.is_some() {
            selected = persisted;
        }
    }
    if targets.is_none() && probe.attached() {
        return Err(StepError::new("select_usage_redis", MissingCacheTargets));
    }
    Ok(selected)
}

pub(super) async fn build_buffer(
    usage_redis: Option<&Arc<RedisCache>>,
    cfg: &Config,
    env: &Env,
) -> StepResult<Option<Arc<RedisCache>>> {
    let wiring = redis_wiring(cfg).map_err(|error| StepError::new("build_buffer_redis", error))?;
    let built = database_steps::build_buffer_redis(cfg, usage_redis, env, &wiring).await;
    built.map_err(|error| StepError::new("build_buffer_redis", error))
}

fn redis_wiring(cfg: &Config) -> Result<RedisCacheWiring, DatabaseStepError> {
    let anchor = Instant::now();
    let inputs = RedisWiringInputs {
        factory: Arc::new(LiveClientFactory::new(None)),
        sink: Arc::new(TracingSink),
        success_clock: Arc::new(EventSystemClock),
        call_ids: Arc::new(|| Uuid::new_v4().to_string()),
        breaker_clock: Arc::new(move || anchor.elapsed()),
    };
    build_redis_wiring(cfg, inputs)
}

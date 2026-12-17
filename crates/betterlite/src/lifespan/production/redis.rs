use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use betterlite_config::types::Config;
use betterlite_logging::logging_service_events::clock::SystemClock as EventSystemClock;
use betterlite_logging::logging_service_events::sink::TracingSink;
use betterlite_redis::redis_cache::RedisCache;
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
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{Env, StepResult, UsageRedisInputs};
use crate::startup_checks::database_steps::{
    self, DatabaseStepError, RedisWiringInputs, build_redis_wiring,
};
#[derive(Default)]
struct MissingTargetsProbe {
    attached: AtomicBool,
}
impl UsageCacheTarget for MissingTargetsProbe {
    fn attach_redis(&self, _redis: Arc<RedisCache>, _default_ttl: Option<f64>) {
        self.attached.store(true, Ordering::SeqCst);
    }
}
impl ConfigCacheTarget for MissingTargetsProbe {
    fn replace_redis(&self, _redis: Arc<RedisCache>) {
        self.attached.store(true, Ordering::SeqCst);
    }
}
#[derive(Debug, Error)]
#[error("the usage Redis was selected but no cache attachment targets were installed")]
struct MissingCacheTargets;

pub(super) async fn attach_usage_redis(
    inputs: UsageRedisInputs<'_>,
) -> StepResult<Option<Arc<RedisCache>>> {
    let settings =
        CoordinationRedisSettings::from_config(&config_json(&inputs.config.document.values))
            .map_err(|error| StepError::new("select_usage_redis", error))?;
    let wiring = redis_wiring(inputs.config, Arc::clone(inputs.factory))
        .map_err(|error| StepError::new("select_usage_redis", error))?;
    let owned = Arc::new(inputs.lookup.clone());
    let secrets: &dyn CoordSecretLookup = &owned;
    let context = ResolveContext {
        secrets,
        env: inputs.env,
    };
    let probe = MissingTargetsProbe::default();
    let attach = UsageAttach {
        caches: usage_caches(inputs.targets, &probe),
        default_redis_ttl: Number::from(inputs.config.sections.redis_cache.default_ttl).as_f64(),
    };
    let initial =
        select_initial_cache(&settings, &context, &wiring, &attach, inputs.previous).await?;
    let selected = select_persisted_cache(inputs, &context, &wiring, &attach, initial).await?;
    if inputs.targets.is_none() && probe.attached.load(Ordering::SeqCst) {
        return Err(StepError::new("select_usage_redis", MissingCacheTargets));
    }
    Ok(selected)
}
async fn select_initial_cache(
    settings: &CoordinationRedisSettings,
    context: &ResolveContext<'_>,
    wiring: &RedisCacheWiring,
    attach: &UsageAttach<'_>,
    previous: Option<&Arc<RedisCache>>,
) -> StepResult<Option<Arc<RedisCache>>> {
    let enable_auth = settings.litellm_settings.enable_redis_auth_cache == Some(true);
    let configured = init_from_config(settings, context, wiring, attach)
        .await
        .map_err(|error| StepError::new("select_usage_redis", error))?;
    if let Some(redis) = configured {
        return Ok(Some(redis));
    }
    let Some(kept) = previous else {
        let fallback = init_env_fallback(
            &settings.litellm_settings,
            wiring,
            context.env,
            &AdminPing,
            attach,
        )
        .await;
        return Ok(fallback);
    };
    attach_to_caches(kept, enable_auth, attach);
    Ok(Some(Arc::clone(kept)))
}
async fn select_persisted_cache(
    inputs: UsageRedisInputs<'_>,
    context: &ResolveContext<'_>,
    wiring: &RedisCacheWiring,
    attach: &UsageAttach<'_>,
    current: Option<Arc<RedisCache>>,
) -> StepResult<Option<Arc<RedisCache>>> {
    let Some(handle) = inputs.db else {
        return Ok(current);
    };
    let persisted = database_steps::select_usage_redis(
        Some(DatabaseHandle::client(handle)),
        inputs.config,
        context,
        wiring,
        attach,
    )
    .await
    .map_err(|error| StepError::new("select_usage_redis", error))?;
    Ok(persisted.or(current))
}
fn usage_caches<'caches>(
    targets: Option<&'caches CacheAttachTargets>,
    probe: &'caches MissingTargetsProbe,
) -> UsageCaches<'caches> {
    targets.map_or(
        UsageCaches {
            spend_counter: probe,
            cli_sso: probe,
            config: probe,
            auth: probe,
        },
        |installed| UsageCaches {
            spend_counter: installed.spend_counter.as_ref(),
            cli_sso: installed.cli_sso.as_ref(),
            config: installed.config.as_target(),
            auth: installed.auth.as_ref(),
        },
    )
}

pub(super) async fn build_buffer(
    usage_redis: Option<&Arc<RedisCache>>,
    cfg: &Config,
    env: &Env,
    factory: Arc<betterlite_redis::redis_live_client::LiveClientFactory>,
) -> StepResult<Option<Arc<RedisCache>>> {
    let wiring =
        redis_wiring(cfg, factory).map_err(|error| StepError::new("build_buffer_redis", error))?;
    let built = database_steps::build_buffer_redis(cfg, usage_redis, env, &wiring).await;
    built.map_err(|error| StepError::new("build_buffer_redis", error))
}
pub(crate) fn redis_wiring(
    cfg: &Config,
    factory: Arc<betterlite_redis::redis_live_client::LiveClientFactory>,
) -> Result<RedisCacheWiring, DatabaseStepError> {
    let anchor = Instant::now();
    let inputs = RedisWiringInputs {
        factory,
        sink: Arc::new(TracingSink),
        success_clock: Arc::new(EventSystemClock),
        call_ids: Arc::new(|| Uuid::new_v4().to_string()),
        breaker_clock: Arc::new(move || anchor.elapsed()),
    };
    build_redis_wiring(cfg, inputs)
}

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_config::types::Config;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::shared_ports::cache::CacheAttachTargets;
use betterlite_server_ops::coord_redis_boot::attach::{
    ConfigCacheTarget, UsageAttach, UsageCacheTarget, UsageCaches,
    attach_usage_redis as attach_to_caches,
};
use betterlite_server_ops::coord_redis_boot::init::{
    AdminPing, init_env_fallback, init_from_config,
};
use betterlite_server_ops::coord_redis_boot::settings::CoordinationRedisSettings;
use serde_json::Number;
use thiserror::Error;

use super::config_json;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{StepResult, UsageRedisInputs};
use crate::lifespan::startup::redis::redis_wiring;
use crate::startup_checks::database_steps::RedisStartup;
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
    let probe = MissingTargetsProbe::default();
    let attach = UsageAttach {
        caches: usage_caches(inputs.targets, &probe),
        default_redis_ttl: Number::from(inputs.config.sections.redis_cache.default_ttl).as_f64(),
    };
    let startup = RedisStartup {
        config: inputs.config,
        secrets: inputs.secrets,
        wiring: &wiring,
    };
    let initial = select_initial_cache(&settings, &startup, &attach, inputs.previous).await?;
    let selected = startup
        .select_usage_redis(inputs.db.map(DatabaseHandle::client), &attach, initial)
        .await
        .map_err(|error| StepError::new("select_usage_redis", error))?;
    if inputs.targets.is_none() && probe.attached.load(Ordering::SeqCst) {
        return Err(StepError::new("select_usage_redis", MissingCacheTargets));
    }
    Ok(selected)
}
async fn select_initial_cache(
    settings: &CoordinationRedisSettings,
    startup: &RedisStartup<'_>,
    attach: &UsageAttach<'_>,
    previous: Option<&Arc<RedisCache>>,
) -> StepResult<Option<Arc<RedisCache>>> {
    let enable_auth = settings.litellm_settings.enable_redis_auth_cache == Some(true);
    let configured = init_from_config(settings, startup.secrets, startup.wiring, attach)
        .await
        .map_err(|error| StepError::new("select_usage_redis", error))?;
    if let Some(redis) = configured {
        return Ok(Some(redis));
    }
    let Some(kept) = previous else {
        let fallback = init_env_fallback(
            &settings.litellm_settings,
            startup.wiring,
            startup.secrets,
            &AdminPing,
            attach,
        )
        .await;
        return Ok(fallback);
    };
    attach_to_caches(kept, enable_auth, attach);
    Ok(Some(Arc::clone(kept)))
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
    secrets: &LiveSecrets,
    factory: Arc<LiveClientFactory>,
) -> StepResult<Option<Arc<RedisCache>>> {
    let wiring =
        redis_wiring(cfg, factory).map_err(|error| StepError::new("build_buffer_redis", error))?;
    RedisStartup {
        config: cfg,
        secrets,
        wiring: &wiring,
    }
    .build_buffer_redis(usage_redis)
    .await
    .map_err(|error| StepError::new("build_buffer_redis", error))
}

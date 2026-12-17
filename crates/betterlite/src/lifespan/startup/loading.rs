use std::sync::Arc;

use betterlite_server::shared_ports::cache::CacheAttachTargets;

use super::Runner;
use super::first::First;
use super::redis::redis_wiring;
use super::shared::Shared;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::router_boot::{
    CacheBoot, CacheBootInputs, RouterBootInputs, boot_cache, boot_router,
};
use crate::lifespan::sync_wiring::values::{SyncValues, sync_values};

pub(super) struct Loaded {
    pub(super) sync_values: SyncValues,
    pub(super) cache: CacheBoot,
}

// load_config's lines: litellm_config_cache before anything can attach a Redis to it, the cache, then the router
pub(super) fn load(
    runner: &mut Runner<'_>,
    first: &First,
    shared: &Shared,
) -> Result<Loaded, LifespanError> {
    let config = &runner.inputs.config;
    let param_cache = config.sections.config_param_cache.clone();
    let values = sync_values(
        &config.general_settings,
        param_cache,
        Arc::clone(&first.clock),
    )?;
    let wiring = redis_wiring(config, Arc::clone(&shared.redis_factory))
        .map_err(|error| StepError::new("boot_cache", error))?;
    let cache = boot_cache(CacheBootInputs {
        config,
        secrets: shared.secrets.as_ref(),
        environment: &runner.inputs.environment,
        usage_redis: None,
        attach: CacheAttachTargets {
            spend_counter: Arc::clone(&first.spend_counter_cache),
            cli_sso: Arc::clone(&first.cli_sso_cache),
            config: Arc::clone(&values.config_cache),
            auth: Arc::clone(&shared.auth_cache.cache),
        },
        wiring: Arc::new(wiring),
        router: Arc::clone(&shared.router),
        clock: Arc::clone(&first.clock),
    })?;
    let timezones = runner.inputs.startup.timezones();
    boot_router(RouterBootInputs {
        config: &mut runner.inputs.config,
        secrets: shared.secrets.as_ref(),
        environment: &runner.inputs.environment,
        timezones: &timezones,
        cache: &cache,
        handle: shared.router.as_ref(),
    })?;
    Ok(Loaded {
        sync_values: values,
        cache,
    })
}

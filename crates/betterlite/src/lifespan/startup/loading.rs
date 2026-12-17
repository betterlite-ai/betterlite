use std::path::Path;
use std::sync::Arc;

use betterlite_server::shared_ports::cache::CacheAttachTargets;

use super::Runner;
use super::first::First;
use super::redis::redis_wiring;
use super::shared::Shared;
use crate::db_object_sync::prompts::Prompts;
use crate::lifespan::config_load::alerting::apply_alerting;
use crate::lifespan::config_load::prompts::load_prompts;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::router_boot::{
    CacheBoot, CacheBootInputs, RouterBootInputs, boot_cache, boot_router,
};
use crate::lifespan::sync_wiring::values::{SyncValues, sync_values};

pub(super) struct Loaded {
    pub(super) sync_values: SyncValues,
    pub(super) cache: CacheBoot,
    pub(super) prompts: Prompts,
}

// load_config's lines: litellm_config_cache first, the cache, alerting, the router, then the prompts
pub(super) async fn load(
    runner: &mut Runner<'_>,
    first: &First,
    shared: &Shared,
    config_path: Option<&str>,
) -> Result<Loaded, LifespanError> {
    let settings = &runner.inputs.config;
    let param_cache = settings.sections.config_param_cache.clone();
    let clock = Arc::clone(&first.clock);
    let values = sync_values(&settings.general_settings, param_cache, clock)?;
    let cache = caches(runner, first, shared, &values)?;
    apply_alerting(&runner.inputs.config, Arc::clone(&shared.proxy_logging))?;
    let timezones = runner.inputs.startup.timezones();
    boot_router(RouterBootInputs {
        config: &mut runner.inputs.config,
        secrets: shared.secrets.as_ref(),
        environment: &runner.inputs.environment,
        timezones: &timezones,
        cache: &cache,
        handle: shared.router.as_ref(),
    })?;
    let file = config_path.map(Path::new);
    let callbacks = Arc::clone(&shared.callbacks);
    let prompts = load_prompts(&runner.inputs.config, file, callbacks).await?;
    Ok(Loaded {
        sync_values: values,
        cache,
        prompts,
    })
}

fn caches(
    runner: &Runner<'_>,
    first: &First,
    shared: &Shared,
    values: &SyncValues,
) -> Result<CacheBoot, LifespanError> {
    let config = &runner.inputs.config;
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
    Ok(cache)
}

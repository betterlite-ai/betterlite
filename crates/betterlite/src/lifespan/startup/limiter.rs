use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_server::proxy_logging::adapters::limiter::legacy::{
    LegacyLimiterInputs, legacy_limiter,
};

use super::Runner;
use super::first::First;
use super::shared::Shared;
use crate::lifespan::error::{LifespanError, StepError};

// hooks/__init__.py L33: LEGACY_MULTI_INSTANCE_RATE_LIMITING swaps the parallel request limiter for the legacy handler
pub(super) fn install(
    runner: &Runner<'_>,
    first: &First,
    shared: &Shared,
) -> Result<(), LifespanError> {
    let sections = &runner.inputs.config.sections;
    if !sections.proxy_hook_selection.legacy_rate_limiting {
        return Ok(());
    }
    let limiter = legacy_limiter(LegacyLimiterInputs {
        usage_cache: shared.proxy_logging.internal_usage_cache(),
        router: Arc::clone(&shared.router),
        tasks: Arc::new(first.tasks.clone()),
        set_verbose: matches!(sections.verbose_hooks.set_verbose, JsonValue::Bool(true)),
    });
    shared
        .proxy_logging
        .install_legacy_limiter(limiter)
        .map_err(|error| StepError::new("install_legacy_limiter", error))?;
    Ok(())
}

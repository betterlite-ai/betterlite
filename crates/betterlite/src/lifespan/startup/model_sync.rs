pub(super) mod deployment;
pub mod leases;

use std::sync::Arc;

use betterlite_config::types::Config;

use super::shared::Resolved;
use crate::deployment_sync::config_params::CachedConfigParams;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::error::StepError;
use crate::lifespan::sync_wiring::reload_sources::{
    ReloadBuild, ReloadSourceInputs, reload_sources,
};
use crate::lifespan::sync_wiring::values::{SyncValues, config_params};

// ModelSync's values that exist before the Redis selection; the spend leases join them once it ran.
pub(super) struct ModelSyncParts {
    pub(super) reload: ReloadBuild,
    pub(super) config_params: Arc<CachedConfigParams>,
}

// the periodic check reloads the service start seeded, through the fetch it seeded with
pub(super) fn build(
    config: &Config,
    resolved: &Resolved,
    values: &SyncValues,
    database: Option<&DatabaseHandle>,
) -> Result<ModelSyncParts, StepError> {
    let reload = reload_sources(ReloadSourceInputs {
        config,
        client: &resolved.chat.client,
        cost_map: &resolved.cost_map,
        fetch: &resolved.fetch,
    })
    .map_err(|source| StepError::new("reload_sources", source))?;
    Ok(ModelSyncParts {
        reload,
        config_params: config_params(values, database),
    })
}

mod tests;

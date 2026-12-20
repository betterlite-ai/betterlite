pub(super) mod deployment;
pub mod leases;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;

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

pub(super) fn build(
    config: &Config,
    environment: &BTreeMap<String, String>,
    client: &ProxiedClient,
    values: &SyncValues,
    database: Option<&DatabaseHandle>,
) -> Result<ModelSyncParts, StepError> {
    let reload = reload_sources(ReloadSourceInputs {
        config,
        environment,
        client,
    })
    .map_err(|source| StepError::new("reload_sources", source))?;
    Ok(ModelSyncParts {
        reload,
        config_params: config_params(values, database),
    })
}

mod tests;

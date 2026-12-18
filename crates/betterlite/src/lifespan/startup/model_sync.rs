use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::error::StepError;
use crate::lifespan::started::model_sync::ModelSync;
use crate::lifespan::sync_wiring::reload_sources::{
    ReloadBuild, ReloadSourceInputs, reload_sources,
};
use crate::lifespan::sync_wiring::values::{SyncValues, config_params};

pub(super) fn build(
    config: &Config,
    environment: &BTreeMap<String, String>,
    client: &ProxiedClient,
    values: &SyncValues,
    database: Option<&DatabaseHandle>,
) -> Result<ModelSync, StepError> {
    let ReloadBuild {
        sources,
        cost_map,
        beta_headers,
    } = reload_sources(ReloadSourceInputs {
        config,
        environment,
        client,
    })
    .map_err(|source| StepError::new("reload_sources", source))?;
    Ok(ModelSync {
        reload_sources: sources,
        cost_map,
        beta_headers,
        config_params: config_params(values, database),
    })
}

mod tests;

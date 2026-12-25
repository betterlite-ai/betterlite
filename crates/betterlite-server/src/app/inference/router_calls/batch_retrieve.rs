mod tests;

use std::sync::Arc;

use betterlite_router_ports::call_ports::batch_retrieve::{HealthyListAdapter, ModelListAdapter};
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::router_batch_retrieve::{
    HealthyDeploymentList, ModelDeploymentList, RouterBatchRetrieve,
};
use betterlite_sdk::router_call_contract::GenericCallExecutor;

use super::completion_parts;
use crate::app::inference::router_completion::RouterPortError;
use crate::routing::router_core::startup::startup_services;
use crate::state::ServerState;

// B10142's model list and healthy deployment list over the serving router, which RouterBatchRetrieve and RouterBatchCalls both read.
pub(super) struct BatchLists {
    pub(super) models: Arc<dyn ModelDeploymentList>,
    pub(super) healthy: Arc<dyn HealthyDeploymentList>,
}

pub fn batch_retrieve(
    state: &Arc<ServerState>,
    executor: Arc<dyn GenericCallExecutor>,
) -> Result<RouterBatchRetrieve, RouterPortError> {
    let completion = completion_parts(state)?.completion;
    let lists = batch_lists(state)?;
    Ok(RouterBatchRetrieve::new(
        &completion.parts,
        lists.models,
        lists.healthy,
        executor,
    ))
}

pub(super) fn batch_lists(state: &Arc<ServerState>) -> Result<BatchLists, RouterPortError> {
    let runtime = state
        .token_limits
        .as_ref()
        .ok_or(RouterPortError::MissingTokenLimits)?;
    let handle = Arc::clone(&state.shared.router);
    let services = startup_services(state)
        .map_err(|error| RouterPortError::Services(Box::new(error)))?
        .with_cooldowns(Arc::clone(&runtime.cooldowns), Arc::clone(&handle))
        .with_health(Arc::clone(&runtime.health), &state.config);
    let source: Arc<dyn RouterSource> = handle;
    let models = ModelListAdapter {
        source: Arc::clone(&source),
    };
    let healthy = HealthyListAdapter {
        source,
        services: Arc::new(services),
    };
    Ok(BatchLists {
        models: Arc::new(models),
        healthy: Arc::new(healthy),
    })
}

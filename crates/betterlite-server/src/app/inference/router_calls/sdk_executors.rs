use std::sync::Arc;

use betterlite_models::resolution::CatalogTables;
use betterlite_sdk::router_container::stack::{SessionClock, SessionIds};
use betterlite_sdk::router_container::{container_executors, sdk::ContainerSdk};
use betterlite_sdk::router_video::client::{VideoClient, pool::Pool};
use betterlite_sdk::router_video::executor::video_executors;

use super::containers::container_sdk;
use super::decisions::{ServerDecisions, executors::decisions_executors, server_decisions};
use super::{CallExecutors, error::RouterCallsError};
use crate::state::ServerState;

pub(super) struct SdkExecutors {
    pub(super) containers: Arc<dyn ContainerSdk>,
    pub(super) decisions: Arc<ServerDecisions>,
    pub(super) executors: CallExecutors,
}

pub(super) fn sdk_executors(state: &ServerState) -> Result<SdkExecutors, RouterCallsError> {
    let containers = container_sdk(state);
    let mut executors = container_executors(&containers);
    executors.extend(video_executors(video_client(state)?.entries()));
    let decisions = Arc::new(server_decisions(state).map_err(RouterCallsError::Decisions)?);
    executors.extend(decisions_executors(&decisions));
    Ok(SdkExecutors {
        containers,
        decisions,
        executors,
    })
}

fn video_client(state: &ServerState) -> Result<VideoClient, RouterCallsError> {
    let sections = &state.config.sections;
    let shared = &state.shared;
    let mut catalog = CatalogTables::new(Arc::clone(&shared.model_cost));
    catalog.environment.clone_from(&shared.environment);
    let pool = Pool::new(&state.config, &shared.environment, &shared.client, None)
        .map_err(RouterCallsError::Videos)?;
    Ok(VideoClient {
        pool,
        clock: Box::new(SessionClock::start()),
        ids: Box::new(SessionIds),
        catalog,
        redactor: Arc::clone(&state.redactor),
        timeout_seconds: sections.routing_timeouts.global.seconds,
        python_router: false,
        drop_params: sections.drop_params.policy.global_drop_params,
        settings: sections.resource_sdk_settings.clone(),
    })
}

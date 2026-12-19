use std::sync::Arc;

use axum::Router;
use betterlite_core::api::api_boundaries::ApiLimits;

use crate::api::assistant_thread_routes;
use crate::api::assistant_thread_routes::ports::PassThroughHooks;
use crate::api::assistant_thread_routes::state::{LivePrepare, ProductionCalls, ThreadRouteState};
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let route_state = Arc::new(ThreadRouteState {
        calls: Arc::new(ProductionCalls {
            state: Arc::clone(state),
            transport: Arc::new(state.shared.client.clone()),
        }),
        hooks: Arc::new(PassThroughHooks),
        prepare: Arc::new(LivePrepare),
        limits: ApiLimits::default(),
        timing: state.config.sections.detailed_timing,
        router_configured: !state.executor.deployments.is_empty(),
    });
    assistant_thread_routes::router_with(route_state)
}

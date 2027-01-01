#![allow(
    clippy::disallowed_types,
    reason = "the ROI slot stays empty until mount_roi builds the routes' state, after the lifespan registered the job that reads it"
)]

mod capabilities;
mod catalog;
pub mod gateway;
mod runtime;
mod tests;

use std::sync::{Arc, OnceLock};

use axum::Router;

use self::runtime::RoiRuntime;
use crate::roi_connections::routes as connection_routes;
use crate::roi_connections::routes::connections::CONNECTIONS_TEST_PATH;
use crate::roi_connections::routes::repositories::REPOSITORIES_PATH;
use crate::roi_routes::state::RoiRouteState;
use crate::roi_routes::{IDENTITY_MAP_PATH, REPORT_PATH, SETUP_RESET_PATH, SYNC_PATH, routes};
use crate::roi_settings::route as settings_routes;
use crate::roi_settings::route::SETTINGS_PATH;
use crate::state::ServerState;

// Started, StartupOutputs and Shared carry the one slot, so the refresh job and the routes share one state
pub type RoiSlot = OnceLock<Arc<RoiRouteState>>;

pub(crate) const PATHS: [&str; 7] = [
    SETTINGS_PATH,
    REPOSITORIES_PATH,
    CONNECTIONS_TEST_PATH,
    SYNC_PATH,
    REPORT_PATH,
    IDENTITY_MAP_PATH,
    SETUP_RESET_PATH,
];

// LiteLLM's one _SYNC_MANAGER: the sync routes and the refresh job both read the state the slot holds
pub(crate) fn mount_roi(router: Router, state: &Arc<ServerState>) -> Router {
    let runtime = match RoiRuntime::build(state) {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "the ROI calculator routes are not mounted");
            return router;
        }
    };
    let built = Arc::new(runtime.route_state);
    let held = Arc::clone(state.shared.roi.get_or_init(|| Arc::clone(&built)));
    if !Arc::ptr_eq(&held, &built) {
        tracing::warn!("the ROI slot already held a state, so the routes keep that one");
    }
    router
        .merge(settings_routes::router(runtime.settings))
        .merge(connection_routes::router(runtime.connections))
        .merge(routes(RoiRouteState::clone(&held)))
}

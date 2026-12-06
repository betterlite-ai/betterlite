pub mod deployments;
pub mod query;
pub mod rows;
pub mod store;

mod aggregate;
mod error;
mod handler;
mod sql;
mod tests;

use axum::Router;
use axum::routing::get;

use self::store::ActivityState;

pub(super) const ACTIVITY_PATH: &str = "/global/activity";
pub(super) const MODEL_ACTIVITY_PATH: &str = "/global/activity/model";
pub(super) const PROVIDER_PATH: &str = "/global/spend/provider";

// B8662 merges these paths into B069's spend routes; the module keeps its own Router for the handler tests
pub fn routes(state: ActivityState) -> Router {
    Router::new()
        .route(ACTIVITY_PATH, get(handler::respond))
        .route(MODEL_ACTIVITY_PATH, get(handler::respond))
        .route(PROVIDER_PATH, get(handler::respond))
        .with_state(state)
}

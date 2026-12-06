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

// B8662 merges these paths into B069's spend routes; the module keeps its own Router for the handler tests
pub fn routes(state: ActivityState) -> Router {
    Router::new()
        .route("/global/activity", get(handler::activity_respond))
        .route(
            "/global/activity/model",
            get(handler::model_activity_respond),
        )
        .route(
            "/global/spend/provider",
            get(handler::provider_spend_respond),
        )
        .with_state(state)
}

pub mod query;
pub mod refresh;
pub mod rows;
pub mod state;
pub mod store;

mod charts;
mod end_users;
mod error;
mod reset;
mod tests;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::extract::Extension;
use axum::routing::{get, post};

use self::charts::ChartRoute;
use self::state::DiagnosticsState;

// only the end-user POST carries a body, and the model it decodes has three small fields
pub(crate) const MAX_REQUEST_BYTES: usize = 1024 * 1024;

// B8662 merges these six paths into B069's spend routes; the module keeps its own Router for the handler tests
pub fn routes(state: DiagnosticsState) -> Router {
    Router::new()
        .route(
            "/global/activity/exceptions/deployment",
            get(charts::exceptions_respond).layer(Extension(ChartRoute::Deployment)),
        )
        .route(
            "/global/activity/exceptions",
            get(charts::exceptions_respond).layer(Extension(ChartRoute::Exceptions)),
        )
        .route("/global/spend/reset", post(reset::reset_respond))
        .route("/global/spend/refresh", post(reset::refresh_respond))
        .route(
            "/global/all_end_users",
            get(end_users::all_end_users_respond),
        )
        .route(
            "/global/spend/end_users",
            post(end_users::end_users_spend_respond),
        )
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(state)
}

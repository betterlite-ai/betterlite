use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_ops::tool_policy_routes::routes::POLICY_PATH;
use betterlite_server_ops::tool_reports::handlers::fetch_tool;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

mod tests;

// The POST-only static node shadows the suffix dispatcher here, so the read of a tool named "policy" mounts beside it.
const POLICY_TOOL_NAME: &str = "policy";

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(POLICY_PATH, get(policy_tool))
        .with_state(cli_writer_store(state))
}

async fn policy_tool(State(store): State<Option<Arc<PostgresStore>>>) -> Response {
    fetch_tool(store.as_ref(), POLICY_TOOL_NAME)
        .await
        .map(Json)
        .into_response()
}

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::routing::get;
use betterlite_server_management::user_fields::roles::available_roles;

use crate::state::ServerState;

const PATH: &str = "/user/available_roles";

// ui_get_available_role hides from the schema and gives every authenticated caller the same role map
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(_state: &Arc<ServerState>) -> Router {
    // user_api_key_auth runs as the outer middleware, so the projection itself has no permission gate
    Router::new().route(PATH, get(|| async { Json(available_roles()) }))
}

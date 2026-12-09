use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::routing::get;
use betterlite_server_management::user_fields::roles::available_roles;

use crate::state::ServerState;

const PATH: &str = "/user/available_roles";

// ui_get_available_role: hidden from OpenAPI and the same for every authenticated caller; user_api_key_auth
// runs as the outer middleware, so the projection itself has no permission gate to await.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(_state: &Arc<ServerState>) -> Router {
    Router::new().route(PATH, get(|| async { Json(available_roles()) }))
}

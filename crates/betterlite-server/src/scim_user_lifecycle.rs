use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(_state: &Arc<ServerState>) -> Router {
    // the route owner fills this router
    Router::new()
}

use betterlite_auth::route_match::templates::check_route_access;

const COLLECTION: &str = "/scim/v2/Users";
const RESOURCE: &str = "/scim/v2/Users/{user_id}";

pub(crate) fn admits(route: &str, method: &str) -> bool {
    match method {
        "POST" => route == COLLECTION,
        "PUT" | "DELETE" => check_route_access(route, &[RESOURCE]),
        _ => false,
    }
}

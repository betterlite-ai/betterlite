mod tests;

use std::sync::Arc;

use axum::middleware::from_fn_with_state;
use axum::{Extension, Router};

use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::routes::with_request_timeout;
use crate::state::ServerState;
use crate::utility_routes;

pub(super) fn mount(state: &Arc<ServerState>, auth: AuthSettings) -> Router {
    let routes = utility_routes::routes()
        .with_state(Arc::clone(state))
        .route_layer(from_fn_with_state(auth, auth_route_patterns::stage))
        .layer(Extension(Arc::clone(state)));
    with_request_timeout(routes)
}

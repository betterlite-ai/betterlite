mod tests;

use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;

use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::state::ServerState;
use crate::utility_routes;

pub(super) fn mount(state: &ServerState) -> Router<Arc<ServerState>> {
    // The route table omits supported_openai_params, so apply the shared key check outside that table.
    let auth = AuthSettings {
        master_key: state.config.general_settings.master_key.clone(),
        routes: state.config.sections.auth_route_patterns.clone(),
    };
    utility_routes::routes().route_layer(from_fn_with_state(auth, auth_route_patterns::stage))
}

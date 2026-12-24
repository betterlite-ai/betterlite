use std::sync::Arc;

use axum::Router;

use super::routes::GuardrailRouteState;
use crate::state::ServerState;

pub const fn mount(
    router: Router,
    _state: &Arc<ServerState>,
    _routes: &GuardrailRouteState,
) -> Router {
    // B8668 adds submissions, catalog and custom code here.
    router
}

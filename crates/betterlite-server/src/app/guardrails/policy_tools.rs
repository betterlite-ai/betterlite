use std::future::{Ready, ready};
use std::sync::Arc;

use axum::Router;

use super::routes::GuardrailRouteState;
use crate::state::ServerState;

pub const fn mount(
    router: Router,
    _state: &Arc<ServerState>,
    _routes: &GuardrailRouteState,
) -> Router {
    // B8790 adds the policy tools here.
    router
}

pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // B8790 installs the policy tools at startup.
    ready(())
}

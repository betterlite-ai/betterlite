pub mod routes;

mod tests;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::Router;

use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    // router() runs key auth over these, as LiteLLM's user_api_key_auth dependency does on each cache route
    router.merge(routes::cache_routes(state))
}

#[cfg_attr(test, mutants::skip)]
pub fn mount_public(router: Router, _state: &Arc<ServerState>) -> Router {
    // the area owner adds its public routes
    router.merge(Router::new())
}

#[cfg_attr(test, mutants::skip)]
pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // the area owner fills this startup step
    ready(())
}

use std::sync::Arc;

use axum::Router;

use crate::state::ServerState;

mod errors;
mod events;
mod http;
mod master;
mod run;
mod scheduler;
mod wiring;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let Some(route) = wiring::build(state) else {
        return Router::new();
    };
    scheduler::install(&route);
    http::mount(Arc::new(route))
}

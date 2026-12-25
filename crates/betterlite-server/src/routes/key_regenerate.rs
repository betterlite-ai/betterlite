use std::sync::Arc;

use axum::Router;

use crate::state::ServerState;
use crate::state::shared::routed_stores;

mod errors;
pub(crate) mod fastapi_envelope;
mod http;
mod master;
mod reset;
mod reset_errors;
mod run;
mod scheduler;
mod tests;
pub(super) mod wiring;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let collabs = wiring::collaborators(state, routed_stores(state));
    scheduler::install(&collabs);
    http::mount(Arc::new(collabs))
}

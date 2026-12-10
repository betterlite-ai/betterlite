use std::sync::Arc;

use axum::Router;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

mod errors;
mod events;
pub(crate) mod fastapi_envelope;
mod http;
mod master;
mod reset;
mod reset_errors;
mod run;
mod scheduler;
mod tests;
mod wiring;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let Some(collabs) = wiring::collaborators(state, cli_writer_store(state)) else {
        return Router::new();
    };
    scheduler::install(&collabs);
    http::mount(Arc::new(collabs))
}

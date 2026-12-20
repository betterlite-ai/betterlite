mod error;
mod http;
mod query;
mod state;

use std::sync::Arc;

use axum::Router;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

use self::state::CustomerReadState;

// the three customer reads over the booted server's writer pool
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    http::mount(Arc::new(CustomerReadState {
        database: cli_writer_store(state),
        diagnostics: Arc::clone(&state.proxy_diagnostics.notices),
    }))
}

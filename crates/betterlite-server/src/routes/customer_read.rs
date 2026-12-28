mod error;
mod http;
mod query;
mod state;

use std::sync::Arc;

use axum::Router;

use crate::state::ServerState;
use crate::state::shared::routed_stores;

use self::state::CustomerReadState;

// the three customer reads over the booted server's routed stores
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    http::mount(Arc::new(CustomerReadState {
        database: routed_stores(state),
        diagnostics: Arc::clone(&state.proxy_diagnostics.notices),
    }))
}

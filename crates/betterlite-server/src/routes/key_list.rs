use std::sync::Arc;

use axum::Router;
use axum::routing::get;

use crate::state::ServerState;

mod aliases;
mod list;
mod scope;
mod store;
mod support;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/key/list", get(list::list_keys))
        .route("/key/aliases", get(aliases::key_aliases))
        .with_state(Arc::clone(state))
}

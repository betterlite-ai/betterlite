use crate::api::file_content_route::state::FileContentState;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

// the three content aliases, mounted ahead of the generic file-id routes
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    FileContentState::production(state).router()
}

use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

use self::wiring::UpdateState;

mod checks;
mod effects;
mod grants;
mod http;
mod support;
mod wiring;

mod tests;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    http::mount(Arc::new(UpdateState::build(state)))
}

pub mod directory;
pub mod error;
pub mod filter;
pub mod query;
pub mod route;
pub mod rows;
mod tests;

use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    route::routes(state.shared.db.clone())
}

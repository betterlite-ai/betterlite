use crate::management::spend_facets;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    // B067 adds the rest of the management v1 surface here; the spend-log facets are B1705's routes
    spend_facets::routes(state)
}

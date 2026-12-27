use std::sync::Arc;

use axum::Router;

use crate::api::managed_file_routes::{self, DeleteState};
use crate::app::inference::pre_call::pre_call_step;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let shared = DeleteState {
        server: Arc::clone(state),
        step: pre_call_step(state),
    };
    managed_file_routes::routes(shared)
}

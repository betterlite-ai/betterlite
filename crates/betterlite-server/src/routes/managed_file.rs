use crate::api::managed_file_routes::{self, DeleteState};
use crate::app::inference::pre_call::pre_call_step;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;
use tokio::sync::OnceCell;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let shared = DeleteState {
        exchange: OnceCell::new(),
        server: Arc::clone(state),
        step: pre_call_step(state),
    };
    managed_file_routes::routes(shared)
}

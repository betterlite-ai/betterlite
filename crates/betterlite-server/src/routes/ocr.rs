use std::sync::Arc;

use axum::Router;

use crate::api::ocr_routes::{Pipeline, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    mount(Pipeline {
        server: Arc::clone(state),
        step: pre_call_step(state),
    })
}

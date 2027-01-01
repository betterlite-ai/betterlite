use crate::api::file_read_route::{FILES_PATH, PROVIDER_FILES_PATH, V1_FILES_PATH};
use crate::api::file_upload_route::create;
use crate::state::ServerState;
use axum::{Router, routing::post};
use std::sync::Arc;
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(FILES_PATH, post(create))
        .route(V1_FILES_PATH, post(create))
        .route(PROVIDER_FILES_PATH, post(create))
        .with_state(Arc::clone(state))
}

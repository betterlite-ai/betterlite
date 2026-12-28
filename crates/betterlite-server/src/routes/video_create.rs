use std::sync::Arc;

use axum::Router;
use tokio::sync::OnceCell;

use super::video_content_remix::services;
use super::with_request_timeout;
use crate::api::video_content_remix_routes::Startup;
use crate::api::video_routes::mount;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    with_request_timeout(mount(Arc::new(Startup {
        server: Arc::clone(state),
        build: Box::new(services),
        ready: OnceCell::new(),
    })))
}

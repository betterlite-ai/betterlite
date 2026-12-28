use std::sync::Arc;

use axum::Router;

use super::video_content_remix::startup;
use super::with_request_timeout;
use crate::api::video_routes::mount;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    with_request_timeout(mount(startup(state)))
}

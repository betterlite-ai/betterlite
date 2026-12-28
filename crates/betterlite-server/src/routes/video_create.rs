use std::sync::Arc;

use axum::Router;

use super::video_content_remix::startup;
use super::with_request_timeout;
use crate::api::video_routes::mount;
use crate::app::inference::video_runtime::VideoRuntime;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let runtime = VideoRuntime::build(state).inspect_err(
        |error| tracing::error!(%error, "video generation, list and status unavailable"),
    );
    with_request_timeout(mount(startup(state, runtime)))
}

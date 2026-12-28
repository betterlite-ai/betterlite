use crate::api::video_edit_extension_routes::{Routes, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::video_runtime::VideoRuntime;
use crate::proxy_router::standby::ServingRouter;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    mount(Routes {
        server: Arc::clone(state),
        step: pre_call_step(state),
        serving: ServingRouter::configured(state, |error| {
            tracing::error!(%error, "video catalog unavailable");
        }),
        router: VideoRuntime::build(state).transpose(),
    })
}

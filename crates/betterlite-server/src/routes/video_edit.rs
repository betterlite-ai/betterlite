use crate::api::video_edit_extension_routes::{Routes, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;
use axum::Router;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let standby = ProxyRouter::build(RouterParts::from_config(&state.config, false)).map(Arc::new);
    mount(Routes {
        server: Arc::clone(state),
        step: pre_call_step(state),
        standby: standby
            .inspect_err(|error| tracing::error!(%error,"video catalog unavailable"))
            .ok(),
        router: None,
    })
}

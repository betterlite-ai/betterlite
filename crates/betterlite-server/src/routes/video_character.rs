use std::sync::Arc;

use axum::Router;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_router_ports::proxy_router::parts::RouterParts;

use crate::api::video_character_routes::{Routes, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let standby = if state.shared.router.get().is_none() && !state.config.model_list.is_empty() {
        Some(ProxyRouter::build(RouterParts::from_config(&state.config, false)).map(Arc::new))
    } else {
        None
    };
    mount(Routes {
        server: Arc::clone(state),
        pre_call: pre_call_step(state),
        standby,
        dispatch: Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog)),
    })
}

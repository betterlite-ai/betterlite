use super::model_info_shared::build_router;
use crate::api::video_character_routes::{Routes, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;
use axum::Router;
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use futures_util::FutureExt as _;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let standby = (state.shared.router.get().is_none() && !state.config.model_list.is_empty())
        .then(|| configured(Arc::clone(state)).boxed().shared());
    mount(Routes {
        server: Arc::clone(state),
        pre_call: pre_call_step(state),
        standby,
        dispatch: Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog)),
    })
}

async fn configured(state: Arc<ServerState>) -> Option<Arc<ProxyRouter>> {
    let tasks = state.shared.client.tracker.clone();
    let job = tasks.spawn_blocking(move || build_router(&state.config, |_, _| {}));
    job.await.unwrap_or_else(|error| {
        tracing::error!(%error, "video catalog unavailable");
        None
    })
}

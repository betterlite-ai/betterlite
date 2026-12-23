use crate::api::video_character_routes::{Routes, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::proxy_router::standby::config_router;
use crate::state::ServerState;
use axum::Router;
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use futures_util::FutureExt as _;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let server = Arc::clone(state);
    let pending = async move {
        let tasks = server.shared.client.tracker.clone();
        let job = tasks.spawn_blocking(move || {
            let standby = (server.shared.router.get().is_none()
                && !server.config.model_list.is_empty())
            .then(|| {
                config_router(&server)
                    .inspect_err(|error| {
                        tracing::error!(%error, "the model routes could not build the router");
                    })
                    .ok()
            })
            .flatten();
            Arc::new(Routes {
                server: Arc::clone(&server),
                pre_call: pre_call_step(&server),
                standby,
                dispatch: Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog)),
            })
        });
        job.await
            .inspect_err(|error| tracing::error!(%error, "video routes unavailable"))
            .ok()
    };
    mount(pending.boxed().shared())
}

mod tests;

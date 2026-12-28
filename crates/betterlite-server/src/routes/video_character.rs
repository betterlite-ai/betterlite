use crate::api::video_character_routes::{Routes, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::video_runtime::VideoRuntime;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::standby::config_router;
use crate::state::ServerState;
use axum::{Extension, Router};
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use futures_util::FutureExt as _;
use std::sync::Arc;

fn build_standby(server: &ServerState) -> Option<Arc<ProxyRouter>> {
    if server.shared.router.get().is_some() || server.config.model_list.is_empty() {
        return None;
    }
    match config_router(server) {
        Ok(router) => Some(router),
        Err(error) => {
            tracing::error!(%error, "the model routes could not build the router");
            None
        }
    }
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let built = VideoRuntime::build(state)
        .inspect_err(|error| tracing::error!(%error, "video character calls unavailable"));
    let available = built.is_ok();
    let server = Arc::clone(state);
    let pending = async move {
        if !available {
            return None;
        }
        let tasks = server.shared.client.tracker.clone();
        let job = tasks.spawn_blocking(move || {
            let standby = build_standby(&server);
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
    let router = mount(pending.boxed().shared());
    match built {
        Ok(Some(runtime)) => router.layer(Extension(runtime)),
        Ok(None) | Err(_) => router,
    }
}

mod tests;

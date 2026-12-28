use crate::api::video_character_routes::{Routes, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::video_runtime::VideoRuntime;
use crate::state::ServerState;
use axum::Router;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::entries::deployment_inputs;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use futures_util::FutureExt as _;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let runtime = VideoRuntime::build(state);
    let server = Arc::clone(state);
    let pending = async move {
        let tasks = server.shared.client.tracker.clone();
        let job = tasks.spawn_blocking(move || {
            let parts =
                RouterParts::from_config(&server.config, false, RouterConstruction::default());
            let config_ids = deployment_inputs(&parts.entries, &parts.generated_ids)
                .into_iter()
                .enumerate()
                .filter_map(
                    |(index, mut input)| match input.model_info.shift_remove("id") {
                        Some(Json::Text(id)) => Some((id, index)),
                        Some(_) | None => None,
                    },
                )
                .collect();
            Arc::new(Routes {
                pre_call: pre_call_step(&server),
                server,
                runtime,
                config_ids: Arc::new(config_ids),
                #[cfg(test)]
                standby: None,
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

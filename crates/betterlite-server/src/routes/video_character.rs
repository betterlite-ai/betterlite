use crate::api::video_character_routes::{Routes, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::user_router::UserRouterSource;
use crate::app::inference::video_runtime::VideoRuntime;
use crate::state::ServerState;
use axum::Router;
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use futures_util::FutureExt as _;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let runtime = VideoRuntime::build(state);
    let server = Arc::clone(state);
    let pending = async move {
        Some(Arc::new(Routes {
            pre_call: pre_call_step(&server),
            users: Arc::new(UserRouterSource {
                state: Arc::clone(&server),
            }),
            server,
            runtime,
            dispatch: Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog)),
        }))
    };
    mount(pending.boxed().shared())
}

mod tests;

pub mod attempt_logging;
pub mod attempt_metadata;
pub mod chat_stream;
pub mod completion_target;
pub mod containers;
pub mod default_keys;
pub mod eval_deployments;
pub mod evals;
pub mod failure_logging;
pub mod fine_tuning;
pub mod gateway_compaction;
pub mod google;
pub mod google_agents;
pub mod google_count_tokens;
pub mod google_generation;
pub mod google_interactions;
pub mod google_sdk_call;
pub mod handler_hooks;
pub mod json_tail;
pub mod limit_parity;
pub mod native_compaction;
pub mod own_call_logging;
pub mod pre_call;
pub mod pre_call_hooks;
pub mod priority_parity;
pub mod prompt_runtime;
pub mod provider_chat_step;
pub mod rag;
pub mod response_cache;
pub mod route_ports;
pub mod route_pre_call;
pub mod router_calls;
pub mod router_completion;
pub mod router_routing;
pub mod sdk_hooks;
pub mod search_routes;
pub mod shadow_eval;
pub mod shared_stream_ports;
pub mod skill_calls;
pub mod stream_generator;
pub mod success_logging;
pub mod suggest_model;
mod tests;
pub mod user_router;
pub mod utility;
pub mod vector_files;
pub mod video_runtime;

use std::sync::Arc;

use axum::{Extension, Router};

use crate::api::container_file_routes::{self, ContainerFileRoutes};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_search_routes;
use crate::app::inference::router_calls::RouterCalls;
use crate::routes::with_request_timeout;
use crate::routing::strategy_registration;
use crate::server::ServerError;
use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>, calls: &RouterCalls) -> Router {
    let options = ProcessorSettings {
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        user_model: state.shared.cli.user_model.clone(),
        user_temperature: state.shared.cli.cli_overrides.temperature,
        user_request_timeout: state.shared.cli.cli_overrides.request_timeout,
        user_max_tokens: state.shared.cli.cli_overrides.max_tokens,
        user_api_base: state.shared.cli.cli_overrides.api_base.clone(),
    };
    let with_search = router.merge(vector_search_routes::routes(state, options));
    let with_evals = evals::mount(with_search, state);
    let with_decisions = with_evals.merge(search_routes::routes(state, calls));
    let with_google = google::mount(with_decisions, state, calls);
    let with_rag = rag::mount(with_google, state);
    let with_containers = with_rag.merge(ContainerFileRoutes::routes(state));
    fine_tuning::mount::mount(with_containers, state)
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let utilities = utility::mount(state)
        .with_state(Arc::clone(state))
        .layer(Extension(Arc::clone(state)));
    let public = router.merge(with_request_timeout(utilities));
    container_file_routes::reject_methods(public)
}

#[cfg_attr(test, mutants::skip)]
pub async fn start(state: &Arc<ServerState>) -> Result<(), ServerError> {
    // the strategy registration reads the startup router, which the lifespan installs before the server starts
    strategy_registration::start(state).await
}

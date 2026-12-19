pub mod chat_stream;
pub mod containers;
pub mod default_keys;
pub mod eval_deployments;
pub mod evals;
pub mod failure_logging;
pub mod gateway_compaction;
pub mod google;
pub mod google_agents;
pub mod google_count_tokens;
pub mod google_generation;
pub mod google_interactions;
pub mod google_sdk_call;
pub mod limit_parity;
pub mod native_compaction;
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
pub mod user_router;
pub mod utility;
pub mod vector_files;
pub mod video_runtime;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::Router;

use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_search_routes;
use crate::auth::auth_route_patterns::AuthSettings;
use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let options = ProcessorSettings {
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        user_model: None,
        user_temperature: None,
        user_request_timeout: None,
        user_max_tokens: None,
        user_api_base: None,
    };
    router.merge(vector_search_routes::routes(state, options))
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    // The route table omits supported_openai_params, so apply the shared key check outside that table.
    router.merge(utility::mount(
        state,
        AuthSettings {
            master_key: state.config.general_settings.master_key.clone(),
            routes: state.config.sections.auth_route_patterns.clone(),
        },
    ))
}

#[cfg_attr(test, mutants::skip)]
pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // the area owner fills this startup step
    ready(())
}

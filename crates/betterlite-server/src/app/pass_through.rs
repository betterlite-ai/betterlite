pub mod configured;
pub mod llm_pipeline;
pub mod ports;
pub mod routes;
pub mod sockets;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::Router;
use axum::handler::Handler as _;

use self::configured::configured_fallback;
use self::routes::deps::PassThroughState;
use self::routes::{aws_speech, langfuse, openai_common, saas_vgw, vertex_azure};
use crate::state::ServerState;

// proxy_server.py's include order: the openai pass-through router, the llm_passthrough families, then the configured endpoints
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let Some(ps) = pass_through_state(state) else {
        return router;
    };
    let mut mounted = openai_common::mount(router, &ps);
    mounted = aws_speech::mount(mounted, &ps);
    mounted = vertex_azure::mount(mounted, &ps);
    mounted = saas_vgw::mount(mounted, &ps);
    // the only fallback set in the app: a path no configured endpoint matches still gets the 404 Not Found body
    mounted.fallback_service(configured_fallback.with_state(ps.dispatch))
}

// The family routes FastAPI serves without user_api_key_auth; both mounts are stubs until B8606 and B103 fill them
#[cfg_attr(test, mutants::skip)]
pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let Some(ps) = pass_through_state(state) else {
        return router;
    };
    let mounted = openai_common::mount_public(router, &ps);
    langfuse::mount_public(mounted, &ps)
}

// A server whose pass-through state cannot be built keeps every other route, and these paths answer 404
fn pass_through_state(state: &Arc<ServerState>) -> Option<PassThroughState> {
    match PassThroughState::new(state) {
        Ok(ps) => Some(ps),
        Err(error) => {
            tracing::error!(%error, "the pass-through routes are not mounted");
            None
        }
    }
}

#[cfg_attr(test, mutants::skip)]
pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // the area owner fills this startup step
    ready(())
}

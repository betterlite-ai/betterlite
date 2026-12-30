pub mod configured;
pub mod llm_pipeline;
pub mod ports;
pub mod routes;
pub mod sockets;

use std::future::{Ready, ready};
use std::sync::{Arc, PoisonError};

use axum::Router;
use axum::extract::{MatchedPath, Request};
use axum::handler::Handler as _;

use self::configured::configured_fallback;
use self::configured::matching::{RouteMatch, match_route};
use self::routes::deps::PassThroughState;
use self::routes::deps::config;
use self::routes::{aws_speech, langfuse, openai_common, saas_vgw, vertex_azure};
use crate::state::ServerState;

// B3617's and B8520's templates, which no route table the route gate reads lists
const CONFIG_ROUTES: [&str; 3] = [
    "/config/pass_through_endpoint",
    "/config/pass_through_endpoint/{endpoint_id}",
    "/config/pass_through_endpoint/team/{team_id}",
];

// LiteLLM includes the openai and llm pass-through routers, then the config router; every family mounts at startup
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let configured_routes = config::routes(state);
    let Some(ps) = pass_through_state(state) else {
        return router.merge(configured_routes);
    };
    let with_openai = openai_common::mount(router, &ps);
    let with_speech = aws_speech::mount(with_openai, &ps);
    let with_vertex = vertex_azure::mount(with_speech, &ps);
    let with_saas = saas_vgw::mount(with_vertex, &ps);
    // the only fallback in the app: a configured endpoint, or the 404 Not Found body for a miss
    with_saas
        .merge(configured_routes)
        .fallback_service(configured_fallback.with_state(ps.dispatch.clone()))
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let Some(ps) = pass_through_state(state) else {
        return router;
    };
    let with_openai = openai_common::mount_public(router, &ps);
    langfuse::mount_public(with_openai, &ps)
}

#[cfg_attr(test, mutants::skip)]
pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // the area owner fills this startup step
    ready(())
}

// the route gate admits the config routes and every path the shared route table holds, so the fallback answers it
pub(crate) fn is_mounted(request: &Request) -> bool {
    let extensions = request.extensions();
    let config_route = extensions
        .get::<MatchedPath>()
        .is_some_and(|path| CONFIG_ROUTES.contains(&path.as_str()));
    config_route
        || extensions
            .get::<Arc<ServerState>>()
            .is_some_and(|server| configured(server, request))
}

fn configured(server: &ServerState, request: &Request) -> bool {
    let routes = server
        .shared
        .config_sync
        .pass_through
        .routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let found = match_route(&routes, request.uri().path(), request.method().as_str());
    drop(routes);
    !matches!(found, RouteMatch::Missing)
}

// a failed build leaves the families and the configured fallback unmounted, and says why
fn pass_through_state(state: &Arc<ServerState>) -> Option<PassThroughState> {
    PassThroughState::new(state)
        .inspect_err(|error| {
            tracing::error!(%error, "the pass-through state cannot be built, so no pass-through family or configured endpoint is mounted");
        })
        .ok()
}

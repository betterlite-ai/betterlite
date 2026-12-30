pub mod configured;
pub mod llm_pipeline;
pub mod ports;
pub mod routes;
pub mod sockets;

use std::future::{Ready, ready};
use std::sync::{Arc, PoisonError};

use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::handler::Handler as _;
use axum::response::Response;

use self::configured::matching::{RouteMatch, match_route};
use self::configured::{ConfiguredDispatch, configured_fallback};
use self::routes::deps::PassThroughState;
use self::routes::deps::adapters::factory_parts;
use self::routes::deps::config;
use self::routes::{aws_speech, langfuse, openai_common, saas_vgw, vertex_azure};
use crate::state::ServerState;

// B3617's and B8520's templates; the route gate's management area admits them
pub(crate) const PATHS: [&str; 3] = [
    "/config/pass_through_endpoint",
    "/config/pass_through_endpoint/{endpoint_id}",
    "/config/pass_through_endpoint/team/{team_id}",
];

// LiteLLM includes the openai and llm pass-through routers, then the config router; every family mounts at startup
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let configured_routes = config::routes(state);
    let Some(built) = pass_through_state(state) else {
        return router.merge(configured_routes);
    };
    let ps = Arc::new(built);
    let with_openai = openai_common::mount(router, &ps);
    let with_speech = aws_speech::mount(with_openai, &ps);
    let with_vertex = vertex_azure::mount(with_speech, &ps);
    let with_saas = saas_vgw::mount(with_vertex, &ps);
    // the only fallback in the app: a configured endpoint, or the 404 Not Found body for a miss
    with_saas
        .merge(configured_routes)
        .fallback_service(bound_fallback.with_state(ps))
}

// B8643's fallback over a handler bound to this request's reservation
async fn bound_fallback(State(ps): State<Arc<PassThroughState>>, request: Request) -> Response {
    let handler = Arc::new(ps.request_handler(request.extensions()));
    let routes = Arc::clone(&ps.registries.routes);
    let dispatch = ConfiguredDispatch::new(handler, factory_parts(&ps.routes), routes);
    configured_fallback(State(dispatch), request).await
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

// what the shared route table holds for a request no router matched, so the route gate answers it before key auth runs
pub(crate) fn configured_route(request: &Request) -> Option<RouteMatch> {
    let extensions = request.extensions();
    if extensions.get::<MatchedPath>().is_some() {
        return None;
    }
    let server = extensions.get::<Arc<ServerState>>()?;
    let routes = server
        .shared
        .config_sync
        .pass_through
        .routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let found = match_route(&routes, request.uri().path(), request.method().as_str());
    drop(routes);
    (!matches!(found, RouteMatch::Missing)).then_some(found)
}

// a failed build leaves the families and the configured fallback unmounted, and says why
fn pass_through_state(state: &Arc<ServerState>) -> Option<PassThroughState> {
    PassThroughState::new(state)
        .inspect_err(|error| {
            tracing::error!(%error, "the pass-through state cannot be built, so no pass-through family or configured endpoint is mounted");
        })
        .ok()
}

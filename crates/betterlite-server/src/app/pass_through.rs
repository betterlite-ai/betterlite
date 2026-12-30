pub mod configured;
pub mod llm_pipeline;
pub mod ports;
pub mod routes;
pub mod sockets;

use std::future::{Future, Ready, ready};
use std::pin::pin;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::handler::Handler as _;
use axum::http::StatusCode;
use axum::response::Response;
use futures_util::future::{Either, select};
use tokio::sync::Notify;
use tokio::time::timeout;

use self::configured::answers::exception_response;
use self::configured::matching::{RouteMatch, match_route};
use self::configured::{ConfiguredDispatch, configured_fallback};
use self::routes::deps::PassThroughState;
use self::routes::deps::adapters::factory_parts;
use self::routes::deps::config;
use self::routes::{aws_speech, langfuse, openai_common, saas_vgw, vertex_azure};
use crate::error_body::json_error;
use crate::passthrough_route_factory::read_request_body;
use crate::state::ServerState;

// key auth and the body read of a configured endpoint share this deadline; the upstream call after them has its own
const CONFIGURED_INTAKE: Duration = Duration::from_secs(90);

// the gate's mark on a configured request: the fallback signals it once the body is in
#[derive(Clone)]
pub(crate) struct IntakeDone(pub(crate) Arc<Notify>);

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

// B8643's fallback over a handler bound to this request's reservation, held until the reply's last frame is out
async fn bound_fallback(State(ps): State<Arc<PassThroughState>>, mut request: Request) -> Response {
    // only an endpoint the table serves reads its body, and never past the intake deadline
    if matches!(configured_route(&request), Some(RouteMatch::Found { .. })) {
        let read = timeout(CONFIGURED_INTAKE, read_request_body(&mut request)).await;
        if let Some(IntakeDone(done)) = request.extensions().get::<IntakeDone>() {
            done.notify_one();
        }
        match read {
            Ok(Ok(body)) => *request.body_mut() = Body::from(body),
            Ok(Err(failure)) => return exception_response(&failure),
            Err(_elapsed) => return intake_timeout(),
        }
    }
    let (routes, held) = ps.routes.bound(request.extensions());
    let (handler, parts) = factory_parts(routes);
    let table = Arc::clone(&ps.registries.routes);
    let dispatch = ConfiguredDispatch::new(handler, parts, table);
    held.attach(configured_fallback(State(dispatch), request).await)
}

fn intake_timeout() -> Response {
    json_error(
        StatusCode::REQUEST_TIMEOUT,
        "request timed out",
        "invalid_request_error",
        "408",
    )
}

// the route gate's wait on a configured request: 408 if key auth and the body read outlast the deadline, then no limit
pub(crate) async fn within_intake<Serving>(serving: Serving, done: &Notify) -> Response
where
    Serving: Future<Output = Response>,
{
    let running = pin!(serving);
    let intake = pin!(timeout(CONFIGURED_INTAKE, done.notified()));
    match select(running, intake).await {
        Either::Left((response, _intake)) => response,
        Either::Right((Ok(()), rest)) => rest.await,
        Either::Right((Err(_elapsed), _rest)) => intake_timeout(),
    }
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

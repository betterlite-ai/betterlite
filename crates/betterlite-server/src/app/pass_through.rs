pub mod configured;
pub mod llm_pipeline;
pub mod ports;
pub mod routes;
pub mod sockets;

use std::future::{Future, ready};
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::handler::Handler as _;
use axum::http::header::{ALLOW, HeaderValue};
use axum::http::uri::PathAndQuery;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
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
use crate::api::vector_file_routes::failure::detail_response;
use crate::error_body::json_error;
use crate::passthrough::route_registration::{PassThroughRoutes, SharedPassThroughRoutes};
use crate::passthrough_route_factory::read_request_body;
use crate::state::ServerState;

const CONFIGURED_INTAKE: Duration = Duration::from_secs(90);

#[derive(Clone)]
pub(crate) struct IntakeDone(pub(crate) Arc<Notify>);

pub(crate) const PATHS: [&str; 3] = [
    "/config/pass_through_endpoint",
    "/config/pass_through_endpoint/{endpoint_id}",
    "/config/pass_through_endpoint/team/{team_id}",
];

// a mounted family's route templates in the application's key auth stack, each with the methods it answers
pub(crate) type IntakeMethods = fn(&MatchedPath) -> Option<&'static [&'static str]>;

// route_match refuses another method on these templates and starts the intake deadline ahead of key auth; the family's route ends the intake once the key auth stage hands the request on
pub(crate) const INTAKE_ROUTES: [IntakeMethods; 4] = [
    aws_speech::methods,
    vertex_azure::methods,
    openai_common::native::intake_methods,
    openai_common::sockets::relay_methods,
];

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let configured_routes = config::routes(state);
    let Some(ps) = pass_through_state(state).map(Arc::new) else {
        return router.merge(configured_routes);
    };
    let with_openai = openai_common::mount(router, &ps);
    let with_speech = aws_speech::mount(with_openai, &ps);
    let with_vertex = vertex_azure::mount(with_speech, &ps);
    saas_vgw::mount(with_vertex, &ps)
        .merge(configured_routes)
        .fallback_service(bound_fallback.with_state(ps))
}

fn bound_fallback(
    State(ps): State<Arc<PassThroughState>>,
    request: Request,
) -> impl Future<Output = Response> {
    let table = &ps.registries.routes;
    let live = table.lock().unwrap_or_else(PoisonError::into_inner);
    let found = match_route(&live, request.uri().path(), request.method().as_str());
    if matches!(found, RouteMatch::Missing) {
        return Either::Left(ready(detail_response(404, "Not Found")));
    }
    if let RouteMatch::WrongMethod { allow } = found {
        drop(live);
        let refusal = detail_response(405, "Method Not Allowed");
        match HeaderValue::try_from(allow.join(", ")) {
            Ok(value) => return Either::Left(ready(([(ALLOW, value)], refusal).into_response())),
            Err(error) => tracing::warn!(%error, "invalid pass-through Allow header"),
        }
        return Either::Left(ready(refusal));
    }
    // The fallback matches internally. Give it exactly the table used for intake.
    let frozen = PassThroughRoutes {
        table: live.table.clone(),
        registry: live.registry.clone(),
        endpoints: live.endpoints.clone(),
        remembered: live.remembered.clone(),
        openai_routes: Vec::new(),
    };
    drop(live);
    let read_body = matches!(found, RouteMatch::Found { .. });
    let routes = Arc::new(Mutex::new(frozen));
    Either::Right(dispatch_configured(ps, request, read_body, routes))
}

async fn dispatch_configured(
    ps: Arc<PassThroughState>,
    mut request: Request,
    read_body: bool,
    table: SharedPassThroughRoutes,
) -> Response {
    if read_body {
        match timeout(CONFIGURED_INTAKE, buffer_request(&mut request)).await {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => return *refusal,
            Err(_elapsed) => return intake_timeout(),
        }
        if let Some(IntakeDone(done)) = request.extensions().get::<IntakeDone>() {
            done.notify_one();
        }
    }
    let (routes, held) = match ps.routes.bound(request.extensions()) {
        Ok(bound) => bound,
        Err(error) => return exception_response(&error),
    };
    let (handler, parts) = factory_parts(routes);
    let dispatch = ConfiguredDispatch::new(handler, parts, table);
    held.attach(configured_fallback(State(dispatch), request).await)
}

// Public routes can skip key auth, so intake must still cover the whole upload.
pub(crate) async fn buffer_request(request: &mut Request) -> Result<(), Box<Response>> {
    let body = read_request_body(request)
        .await
        .map_err(|failure| Box::new(exception_response(&failure)))?;
    *request.body_mut() = Body::from(body);
    Ok(())
}

// uvicorn hands Starlette the decoded path while axum matches the raw one, so an escape of an unreserved character (RFC 3986 section 2.3) is written plain; a reserved one such as / or % stays as sent, and a path with a malformed escape stays whole, so no new escape forms
#[must_use]
pub fn decode_unreserved(path: &str) -> String {
    let mut pieces = path.split('%');
    let mut plain = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        let hex = piece
            .get(..2)
            .filter(|digits| digits.bytes().all(|digit| digit.is_ascii_hexdigit()));
        let (Some(digits), Some(rest)) = (hex, piece.get(2..)) else {
            return path.to_owned();
        };
        let unreserved = u8::from_str_radix(digits, 16)
            .ok()
            .filter(|octet| octet.is_ascii_alphanumeric() || b"-._~".contains(octet));
        if let Some(octet) = unreserved {
            plain.push(char::from(octet));
        } else {
            plain.push('%');
            plain.push_str(digits);
        }
        plain.push_str(rest);
    }
    plain
}

// the path is written plain before any route or auth stack is picked
pub(crate) async fn unreserved_path(mut request: Request) -> Request {
    let path = request.uri().path();
    if !path.contains('%') {
        return request;
    }
    let mut target = decode_unreserved(path);
    if let Some(query) = request.uri().query() {
        target.push('?');
        target.push_str(query);
    }
    let Ok(plain) = PathAndQuery::try_from(target) else {
        return request;
    };
    let mut parts = request.uri().clone().into_parts();
    parts.path_and_query = Some(plain);
    if let Ok(uri) = Uri::from_parts(parts) {
        *request.uri_mut() = uri;
    }
    request
}

fn intake_timeout() -> Response {
    json_error(
        StatusCode::REQUEST_TIMEOUT,
        "request timed out",
        "invalid_request_error",
        "408",
    )
}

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

pub(crate) fn configured_route(
    table: &SharedPassThroughRoutes,
    request: &Request,
) -> Option<RouteMatch> {
    if request.extensions().get::<MatchedPath>().is_some() {
        return None;
    }
    let routes = table.lock().unwrap_or_else(PoisonError::into_inner);
    let found = match_route(&routes, request.uri().path(), request.method().as_str());
    drop(routes);
    (!matches!(found, RouteMatch::Missing)).then_some(found)
}

fn pass_through_state(state: &Arc<ServerState>) -> Option<PassThroughState> {
    PassThroughState::new(state)
        .inspect_err(|error| {
            tracing::error!(%error, "the pass-through state cannot be built, so no pass-through family or configured endpoint is mounted");
        })
        .ok()
}

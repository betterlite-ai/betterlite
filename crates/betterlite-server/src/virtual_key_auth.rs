mod builder;
pub(crate) mod intake;
pub(crate) mod internal_job;
mod lifecycle;
pub(crate) mod ports;
mod tests;
pub(crate) mod websocket;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::PoisonError;

use axum::body::{Body, Bytes};
use axum::http::{Request, request::Parts};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::auth_admission::destinations::seed_request_destinations;
use betterlite_auth::auth_errors::request_state::{
    DeferredBody, SpanRequest, ensure_parent_span, read_body_deferred,
    record_unparsable_body_failure,
};
use betterlite_auth::auth_route_patterns::canonical::{
    RequestRouteSource, ScopeFields, get_request_route,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;

use self::builder::Builder;
use self::intake::{Received, Source, headers};
use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_common_checks::rule::CommonChecksRule;
use crate::auth::auth_context_sources::PreAuthenticated;
use crate::auth::auth_context_sources::rewrite;
use crate::auth::auth_errors::{FailureContext, ServerPorts};
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::auth_resource_grants::denial_response;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::auth::route_match::decoded_route_path;
use crate::auth::{auth_stage_loop, budget_admission_handoff, rewritten_body};
use crate::state::ServerState;

// A synthetic WebSocket request carries the ASGI scope's own path, which wins over a Host-derived URL.
#[derive(Clone, Default)]
pub(crate) struct RouteScope {
    pub path: String,
    pub root_path: Option<String>,
    pub app_root_path: Option<String>,
}

// The response a denial already built, plus the failure the WebSocket adapter classifies.
pub(crate) struct Denied {
    pub response: Response,
    pub failure: Option<StageFailure>,
}

impl Denied {
    fn unhandled(response: Response) -> Self {
        Self {
            response,
            failure: None,
        }
    }
}

pub(crate) async fn authenticate(
    state: Arc<ServerState>,
    master: Option<SecretString>,
    request: Request<Body>,
    next: Next,
    failure_response: fn(&StageFailure) -> Response,
) -> Response {
    match authorize(state, master, request, failure_response).await {
        Ok(request) => next.run(request).await,
        Err(denied) => denied.response,
    }
}

// Everything user_api_key_auth does before it hands the request to a route, without running the route.
pub(crate) async fn authorize(
    state: Arc<ServerState>,
    master: Option<SecretString>,
    request: Request<Body>,
    failure_response: fn(&StageFailure) -> Response,
) -> Result<Request<Body>, Denied> {
    let limit = max_body_bytes(&request);
    let (mut parts, stream) = request.into_parts();
    let values = headers(&parts);
    let mut received = parts
        .extensions
        .get::<Received>()
        .cloned()
        .unwrap_or_default();
    stamp(&state, &mut received, &parts, &values);
    let bytes = read(stream, limit)?;
    let mut parsed = parse(&state, &parts, &bytes).await?;
    let route = route(&parts);
    let token =
        match builder::resolve(&state, &parts, &route, &mut parsed.body, master.as_ref()).await {
            Ok(token) => token,
            Err(failure) => return Err(deny(parts, &bytes, parsed, failure, failure_response)),
        };
    finish(Finish {
        state,
        parts,
        bytes,
        parsed,
        token,
        route,
        received,
        master,
        failure_response,
    })
    .await
}

fn stamp(state: &ServerState, received: &mut Received, parts: &Parts, values: &intake::Headers) {
    ensure_parent_span(
        received,
        &*state.virtual_key_auth.clock,
        state.virtual_key_auth.telemetry.as_deref(),
        &SpanRequest {
            headers: values,
            url_path: parts.uri.path(),
            route_template: None,
            otel_v2: false,
        },
    );
}

fn read(stream: Body, limit: usize) -> Result<Bytes, Denied> {
    match read_body(stream, limit) {
        Ok(bytes) => Ok(bytes),
        Err(BufferError::TooLarge { observed }) => {
            Err(Denied::unhandled(body_too_large_response(observed, limit)))
        }
        Err(BufferError::Unreadable(_reason)) => Err(Denied::unhandled(unreadable_body_response())),
    }
}

async fn parse(state: &ServerState, parts: &Parts, bytes: &Bytes) -> Result<DeferredBody, Denied> {
    let mut source = Source { parts, bytes, state };
    read_body_deferred(&mut source)
        .await
        .map_err(|_error| Denied::unhandled(unreadable_body_response()))
}

fn deny(
    parts: Parts,
    bytes: &Bytes,
    parsed: DeferredBody,
    failure: StageFailure,
    failure_response: fn(&StageFailure) -> Response,
) -> Denied {
    let request = Request::from_parts(parts, Body::empty());
    let context = FailureContext::of(&request, Some(bytes));
    let response = context.respond(&failure, failure_response);
    // a caller who sent both a bad key and a bad body gets the body's 400, after the auth diagnostics ran
    let response = parsed
        .parse_failure
        .as_ref()
        .map_or(response, denial_response);
    Denied {
        response,
        failure: Some(failure),
    }
}

struct Finish<'request> {
    state: Arc<ServerState>,
    parts: Parts,
    bytes: Bytes,
    parsed: DeferredBody,
    token: UserAPIKeyAuth,
    route: String,
    received: Received,
    master: Option<SecretString>,
    failure_response: fn(&StageFailure) -> Response,
}

async fn finish(finish: Finish<'_>) -> Result<Request<Body>, Denied> {
    let Finish {
        state,
        parts,
        bytes,
        parsed,
        mut token,
        route,
        received,
        master,
        failure_response,
    } = finish;
    let scope = state.virtual_key_auth.scopes.enter();
    lifecycle::prepare(&mut token, &parts.headers);
    seed_request_destinations(
        state.auth_admission.destinations.as_deref(),
        &token,
        Some(&parts.headers),
    );
    if let Some(exception) = parsed.parse_failure.as_ref() {
        drop(scope);
        seal_and_route(&state, &mut token, &route, &parsed.body);
        record_unparsable_body_failure(
            &ServerPorts {
                hook: state.auth_errors.hook(),
            },
            &token,
            exception,
            &route,
        )
        .await;
        return Err(Denied::unhandled(denial_response(exception)));
    }
    let context = lifecycle::context(&state, &parts, &token);
    let mut request = Request::from_parts(parts, Body::from(bytes));
    request.extensions_mut().insert(PreAuthenticated(context));
    let (mut staged, _authenticated, body) =
        staged(&state, request, master.as_deref(), failure_response).await?;
    let rewritten = rewritten_body(&mut staged, body);
    if let Some(applied) = recovered(&staged) {
        staged.extensions_mut().insert(applied);
        restore(&mut staged, rewritten);
        return Ok(staged);
    }
    drop(scope);
    if let Some(handoff) = budget_admission_handoff::run(&staged, rewritten.as_ref())
        && let Err(failure) = handoff.execute().await
    {
        let context = FailureContext::of(&staged, rewritten.as_ref());
        let response = context.respond(&failure, failure_response).await;
        return Err(Denied {
            response,
            failure: Some(failure),
        });
    }
    let mut token = final_token(&staged, token);
    seal_and_route(&state, &mut token, &route, &parsed.body);
    let principal = lifecycle::project_or_warn(&state, &staged, &token);
    staged.extensions_mut().insert(token);
    if let Some(principal) = principal {
        staged.extensions_mut().insert(principal);
    }
    staged.extensions_mut().insert(received);
    restore(&mut staged, rewritten);
    Ok(staged)
}

async fn staged(
    state: &Arc<ServerState>,
    request: Request<Body>,
    master: Option<&SecretString>,
    failure_response: fn(&StageFailure) -> Response,
) -> Result<(Request<Body>, Option<AuthContext>, Option<Bytes>), Denied> {
    let placeholder = SecretString::from(String::new());
    let master = master.unwrap_or(&placeholder);
    let prepared = match rewrite::prepare(request, master, failure_response).await {
        Ok(prepared) => prepared,
        Err(response) => return Err(Denied::unhandled(*response)),
    };
    match Box::pin(auth_stage_loop::run_stages(
        prepared,
        master,
        failure_response,
    ))
    .await
    {
        Ok(output) => Ok(output),
        Err(response) => Err(Denied::unhandled(*response)),
    }
}

fn restore(request: &mut Request<Body>, body: Option<Bytes>) {
    if let Some(bytes) = body {
        *request.body_mut() = Body::from(bytes);
    }
}

// The admission stage replaces the object the request proceeds with when the exception handler recovered it.
fn recovered(request: &Request<Body>) -> Option<UserAPIKeyAuth> {
    let rule = request.extensions().get::<Arc<AuthAdmissionRule>>()?;
    if !rule.recovered.load(Ordering::Acquire) {
        return None;
    }
    rule.applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// common_checks mutates its own copy, so the object the seams read is the one it last wrote.
fn final_token(request: &Request<Body>, fallback: UserAPIKeyAuth) -> UserAPIKeyAuth {
    request
        .extensions()
        .get::<Arc<CommonChecksRule>>()
        .and_then(|rule| {
            rule.tenant
                .applied
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        })
        .unwrap_or(fallback)
}

fn seal_and_route(state: &ServerState, token: &mut UserAPIKeyAuth, route: &str, body: &JsonObject) {
    let model = match body.get("model") {
        Some(Json::Text(model)) => Some(model.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    state.virtual_key_auth.identity_seal.seal(token, model);
    let normalized = state
        .auth_errors
        .routes
        .as_ref()
        .map_or_else(|| route.to_owned(), |routes| routes.normalize_request_route(route));
    betterlite_auth::auth_key_validation::request_identity::request_identity(token).route =
        Some(normalized);
}

fn route(parts: &Parts) -> String {
    let decoded = decoded_route_path(parts.uri.path());
    let url_path = decoded.as_deref().unwrap_or_else(|| parts.uri.path());
    let scope = parts.extensions.get::<RouteScope>().map(|scope| ScopeFields {
        path: Some(scope.path.as_str()),
        root_path: scope.root_path.as_deref(),
        app_root_path: scope.app_root_path.as_deref(),
    });
    get_request_route(&RequestRouteSource {
        scope: Ok(scope),
        url_path,
    })
}

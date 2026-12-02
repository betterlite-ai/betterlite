mod builder;
pub(crate) mod intake;
pub(crate) mod internal_job;
mod lifecycle;
pub(crate) mod ports;
mod tests;
pub(crate) mod websocket;

use std::sync::Arc;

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
use secrecy::SecretString;

use self::builder::Builder;
use self::intake::{Received, Source, headers};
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
    ensure_parent_span(
        &mut received,
        &*state.virtual_key_auth.clock,
        state.virtual_key_auth.telemetry.as_deref(),
        &SpanRequest {
            headers: &values,
            url_path: parts.uri.path(),
            route_template: None,
            otel_v2: false,
        },
    );
    let bytes = match read_body(stream, limit) {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return Err(Denied {
                response: body_too_large_response(observed, limit),
                failure: None,
            });
        }
        Err(BufferError::Unreadable(_reason)) => {
            return Err(Denied {
                response: unreadable_body_response(),
                failure: None,
            });
        }
    };
    let mut source = Source {
        parts: &parts,
        bytes: &bytes,
        state: &state,
    };
    let mut parsed = read_body_deferred(&mut source)
        .await
        .map_err(|_error| Denied {
            response: unreadable_body_response(),
            failure: None,
        })?;
    let decoded = decoded_route_path(parts.uri.path());
    let url_path = decoded.as_deref().unwrap_or_else(|| parts.uri.path());
    let scope = parts
        .extensions
        .get::<RouteScope>()
        .map(|scope| ScopeFields {
            path: Some(scope.path.as_str()),
            root_path: scope.root_path.as_deref(),
            app_root_path: scope.app_root_path.as_deref(),
        });
    let route = get_request_route(&RequestRouteSource {
        scope: Ok(scope),
        url_path,
    });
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
        lifecycle::seal_and_route(&state, &mut token, &route, &parsed.body);
        record_unparsable_body_failure(
            &ServerPorts {
                hook: state.auth_errors.hook(),
            },
            &token,
            exception,
            &route,
        )
        .await;
        return Err(Denied {
            response: denial_response(exception),
            failure: None,
        });
    }
    let context = lifecycle::context(&state, &parts, &token);
    let mut request = Request::from_parts(parts, Body::from(bytes));
    request.extensions_mut().insert(PreAuthenticated(context));
    let (mut staged, _authenticated, body) =
        staged(&state, request, master.as_deref(), failure_response).await?;
    let rewritten = rewritten_body(&mut staged, body);
    if let Some(applied) = lifecycle::recovered(&staged) {
        staged.extensions_mut().insert(applied);
        lifecycle::restore(&mut staged, rewritten);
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
    let mut token = lifecycle::final_token(&staged, token);
    lifecycle::seal_and_route(&state, &mut token, &route, &parsed.body);
    let principal = lifecycle::project_or_warn(&state, &staged, &token);
    staged.extensions_mut().insert(token);
    if let Some(principal) = principal {
        staged.extensions_mut().insert(principal);
    }
    staged.extensions_mut().insert(received);
    lifecycle::restore(&mut staged, rewritten);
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
        Err(response) => {
            return Err(Denied {
                response: *response,
                failure: None,
            });
        }
    };
    match Box::pin(auth_stage_loop::run_stages(
        prepared,
        master,
        failure_response,
    ))
    .await
    {
        Ok(output) => Ok(output),
        Err(response) => Err(Denied {
            response: *response,
            failure: None,
        }),
    }
}

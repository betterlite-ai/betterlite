mod builder;
pub(crate) mod intake;
pub(crate) mod internal_job;
mod lifecycle;
mod pipeline;
pub(crate) mod ports;
#[cfg(any(test, feature = "testing"))]
#[path = "virtual_key_auth/tests/support.rs"]
pub mod test_support;
mod tests;
pub(crate) mod websocket;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, header};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::auth_errors::request_state::{
    RequestTelemetry, SpanRequest, ensure_parent_span, read_body_deferred,
};
use betterlite_auth::auth_request_policy::ip::RequestProvenance;
use betterlite_auth::auth_request_policy::policy::{PreDbRequest, pre_db_read_auth_checks};
use betterlite_auth::auth_route_patterns::canonical::{
    RequestRouteSource, ScopeFields, get_request_route,
};
use betterlite_auth::request_body_safety::RequestBodySafety;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;

use self::builder::Builder;
use self::intake::{Received, Source, headers};
use self::pipeline::{Finish, buffer_denied, deny, finish};
use crate::auth::auth_identity::StageFailure;
use crate::auth::body_buffering::{max_body_bytes, read_body};
use crate::auth::failures::unreadable_body_response;
use crate::auth::request_body_safety::{CoreMetadata, request_model};
use crate::auth::route_match::decoded_route_path;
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
    let (parts, stream) = request.into_parts();
    let values = headers(&parts);
    let mut received = parts
        .extensions
        .get::<Received>()
        .cloned()
        .unwrap_or_default();
    let telemetry: Option<&dyn RequestTelemetry> = match &state.virtual_key_auth.telemetry {
        Some(telemetry) => Some(&**telemetry),
        None => None,
    };
    ensure_parent_span(
        &mut received,
        &*state.virtual_key_auth.clock,
        telemetry,
        &SpanRequest {
            headers: &values,
            url_path: parts.uri.path(),
            route_template: None,
            otel_v2: false,
        },
    );
    let bytes = match read_body(stream, limit) {
        Ok(bytes) => bytes,
        Err(error) => return Err(buffer_denied(error, limit)),
    };
    let mut source = Source {
        parts: &parts,
        bytes: &bytes,
        state: &state,
    };
    let Ok(mut parsed) = read_body_deferred(&mut source).await else {
        return Err(Denied {
            response: unreadable_body_response(),
            failure: None,
        });
    };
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
    let outcome = {
        let builder = Builder {
            state: &state,
            route: &route,
            parts: &parts,
            bytes: &bytes,
            body: &mut parsed.body,
            received: &received,
            master: master.as_ref(),
        };
        builder.run().await
    };
    let resolved = match outcome {
        Ok(resolved) => resolved,
        Err(failure) => return Err(deny(parts, &bytes, parsed, failure, failure_response).await),
    };
    finish(Finish {
        state,
        parts,
        bytes,
        parsed,
        token: resolved.token,
        context: resolved.context,
        presented: resolved.presented,
        route,
        received,
        master,
        failure_response,
    })
    .await
}

// The request facts B744's pre-db checks read before any credential is selected.
#[derive(Clone, Copy)]
pub(super) struct Preflight<'request> {
    pub(super) state: &'request ServerState,
    pub(super) route: &'request str,
    pub(super) headers: &'request HeaderMap,
    pub(super) body: &'request JsonObject,
    pub(super) bytes: &'request [u8],
}

pub(super) fn preflight(preflight: Preflight<'_>) -> Result<(), StageFailure> {
    let slot = &preflight.state.auth_request_policy;
    let content_length = header_text(preflight.headers, header::CONTENT_LENGTH.as_str());
    let forwarded_for = header_text(preflight.headers, "x-forwarded-for");
    let safety = RequestBodySafety {
        body: preflight.body,
        model: request_model(preflight.body),
        allow_client_side_credentials: slot.body_safety.settings.allow_client_side_credentials,
        allowed_hosts: &slot.body_safety.settings.allowed_hosts,
        grants: slot,
        metadata: &CoreMetadata,
        max_fallbacks: slot.body_safety.settings.max_fallbacks,
    };
    let request = PreDbRequest {
        content_length: content_length.as_deref(),
        body: preflight.bytes,
        route: preflight.route,
        provenance: RequestProvenance {
            forwarded_for: forwarded_for.as_deref(),
            client_host: None,
        },
        body_safety: Some(safety),
    };
    pre_db_read_auth_checks(&request, &slot.settings)
        .map_err(|error| StageFailure::AuthRequestPolicy(Box::new(error.into_proxy_exception())))
}

pub(super) fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

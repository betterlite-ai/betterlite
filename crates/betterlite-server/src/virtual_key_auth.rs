mod builder;
pub(crate) mod intake;
pub mod internal_job;
mod lifecycle;
#[cfg(any(test, feature = "testing"))]
#[path = "virtual_key_auth/tests/oracle_support.rs"]
pub mod oracle_support;
mod phase;
mod pipeline;
pub mod ports;
mod stages;
mod tests;
pub mod websocket;

use self::builder::Builder;
use self::intake::{Received, Source};
use self::phase::{Rejected, deny};
use self::pipeline::{Finish, finish};
use crate::auth::auth_headers::lowercased_headers;
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::body_buffering::{max_body_bytes, read_body};
use crate::auth::failures::{buffer_denied, unreadable_body_response};
use crate::auth::request_body_safety::{CoreMetadata, request_model};
use crate::auth::route_match::{PUBLIC_HEALTH_PATHS, decoded_route_path};
use crate::state::ServerState;
use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Request, header};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::auth_errors::request_state::{
    DeferredBody, RequestTelemetry, SpanRequest, ensure_parent_span, read_body_deferred,
};
use betterlite_auth::auth_request_policy::ip::RequestProvenance;
use betterlite_auth::auth_request_policy::policy::{PreDbRequest, pre_db_read_auth_checks};
use betterlite_auth::auth_route_patterns::canonical::{
    RequestRouteSource, ScopeFields, get_request_route,
};
use betterlite_auth::request_body_safety::RequestBodySafety;
use betterlite_models::model_registration::JsonObject;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use secrecy::SecretString;
use std::sync::Arc;
#[derive(Clone, Default)]
pub(crate) struct RouteScope {
    pub path: String,
    pub root_path: Option<String>,
    pub app_root_path: Option<String>,
}
// seed_request_identity's baggage, carried from the auth seam to the handler it wraps
#[derive(Clone)]
pub(crate) struct SeededIdentity(pub(crate) Context);
pub(crate) struct Denied {
    pub(crate) response: Box<Response>,
    pub(crate) failure: Option<Box<StageFailure>>,
}
pub(crate) async fn authenticate(
    state: Arc<ServerState>,
    master: Option<SecretString>,
    request: Request<Body>,
    next: Next,
    failure_response: fn(&StageFailure) -> Response,
) -> Response {
    if PUBLIC_HEALTH_PATHS.contains(&request.uri().path()) {
        return next.run(request).await;
    }
    match Box::pin(authorize(state, master, request, failure_response)).await {
        Ok(mut authenticated_request) => {
            let seeded = authenticated_request
                .extensions_mut()
                .remove::<SeededIdentity>();
            // every span the handler opens after the auth phase closed inherits the identity baggage
            let identity = seeded.map_or_else(Context::current, |SeededIdentity(baggage)| baggage);
            next.run(authenticated_request).with_context(identity).await
        }
        Err(denied) => *denied.response,
    }
}
pub(crate) async fn authorize(
    state: Arc<ServerState>,
    master: Option<SecretString>,
    request: Request<Body>,
    failure_response: fn(&StageFailure) -> Response,
) -> Result<Request<Body>, Denied> {
    // only the server inserts a caller, so a request that already carries one is authenticated and keeps it
    if request.extensions().get::<AuthContext>().is_some() {
        return Ok(request);
    }
    let (parts, bytes, received, mut parsed) = receive_request(&state, request).await?;
    let route = request_route(&parts);
    let scope = state.virtual_key_auth.scopes.enter(&route);
    let builder = Builder {
        state: &state,
        route: &route,
        parts: &parts,
        bytes: &bytes,
        body: &mut parsed.body,
        received: &received,
        master: master.as_ref(),
    };
    // the lookups the builder triggers nest under the live auth phase, as use_span makes it current
    let resolved = match builder.run().with_context(scope.context()).await {
        Ok(resolved) => resolved,
        Err(failure) => {
            let rejected = Rejected {
                parts,
                parsed,
                failure,
            };
            return Err(deny(rejected, &bytes, &*scope, failure_response).await);
        }
    };
    Box::pin(finish(Finish {
        state: Arc::clone(&state),
        parts,
        bytes,
        parsed,
        resolved,
        route,
        received,
        master,
        failure_response,
        scope,
    }))
    .await
}
async fn receive_request(
    state: &Arc<ServerState>,
    request: Request<Body>,
) -> Result<(Parts, Bytes, Received, DeferredBody), Denied> {
    let limit = max_body_bytes(&request);
    let (parts, stream) = request.into_parts();
    let received = mark_received(&parts, state);
    let bytes = read_body(stream, limit)
        .await
        .map_err(|error| buffer_denied(error, limit))?;
    let parsed = parsed_body(state, &parts, &bytes).await?;
    Ok((parts, bytes, received, parsed))
}
fn mark_received(parts: &Parts, state: &ServerState) -> Received {
    let mut received = parts
        .extensions
        .get::<Received>()
        .cloned()
        .unwrap_or_default();
    let values = lowercased_headers(&parts.headers);
    let telemetry: Option<&dyn RequestTelemetry> = state
        .virtual_key_auth
        .telemetry
        .as_ref()
        .map(|telemetry| -> &dyn RequestTelemetry { telemetry.as_ref() });
    ensure_parent_span(
        &mut received,
        &*state.virtual_key_auth.clock,
        telemetry,
        &SpanRequest {
            headers: &values,
            url_path: parts.uri.path(),
            route_template: None,
            otel_v2: state
                .callback_loggers
                .runtime
                .as_ref()
                .is_ok_and(|runtime| runtime.v2_enabled),
        },
    );
    received
}
async fn parsed_body(
    state: &ServerState,
    parts: &Parts,
    bytes: &Bytes,
) -> Result<DeferredBody, Denied> {
    let mut source = Source {
        parts,
        bytes,
        state,
    };
    read_body_deferred(&mut source)
        .await
        .map_err(|_failure| Denied {
            response: Box::new(unreadable_body_response()),
            failure: None,
        })
}
fn request_route(parts: &Parts) -> String {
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
    get_request_route(&RequestRouteSource {
        scope: Ok(scope),
        url_path,
    })
}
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

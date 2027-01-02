mod builder;
pub(crate) mod intake;
pub mod internal_job;
mod lifecycle;
#[cfg(any(test, feature = "testing"))]
#[path = "virtual_key_auth/tests/oracle_support.rs"]
pub mod oracle_support;
mod pipeline;
pub mod ports;
mod stages;
mod tests;
pub mod websocket;

use self::builder::Builder;
use self::intake::{Received, Source};
use self::internal_job::JobClient;
use self::pipeline::{Finish, buffer_denied, deny, finish};
use self::ports::ProjectionError;
use crate::auth::auth_headers::lowercased_headers;
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::body_buffering::{max_body_bytes, read_body};
use crate::auth::failures::unreadable_body_response;
use crate::auth::request_body_safety::{CoreMetadata, request_model};
use crate::auth::route_match::{PUBLIC_HEALTH_PATHS, decoded_route_path};
use crate::auth::stage_request::oauth_data;
use crate::state::ServerState;
use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Request, header};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::auth_admission::error::{AdmissionFailure, from_central};
use betterlite_auth::auth_admission::principal::PrincipalRequest;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::auth_errors::handler::HandlerError;
use betterlite_auth::auth_errors::request_state::{
    DeferredBody, RequestTelemetry, SpanRequest, ensure_parent_span, read_body_deferred,
};
use betterlite_auth::auth_request_policy::ip::RequestProvenance;
use betterlite_auth::auth_request_policy::policy::{self, PolicyError, PreDbRequest};
use betterlite_auth::auth_route_patterns::canonical::{
    RequestRouteSource, ScopeFields, get_request_route,
};
use betterlite_auth::request_body_safety::RequestBodySafety;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use opentelemetry::Context;
use secrecy::SecretString;
use std::sync::Arc;
use tokio::sync::OnceCell;
#[derive(Clone, Default)]
pub(crate) struct RouteScope {
    pub path: String,
    pub root_path: Option<String>,
    pub app_root_path: Option<String>,
}
// A route dependency can populate path and query fields without changing the bounded HTTP body.
#[derive(Clone)]
pub(crate) struct PopulatedRequest {
    pub route: String,
    pub parsed: DeferredBody,
}
// Preflight failures use the original key. The builder records any later header override once.
#[derive(Clone)]
pub(crate) struct BrowserKey(pub SecretString, pub OnceCell<SecretString>);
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
        Ok(authenticated_request) => next.run(authenticated_request).await,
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
    let (mut parts, bytes, received, mut parsed, route) = receive_request(&state, request).await?;
    let scope = state.virtual_key_auth.scopes.enter();
    let builder = Builder {
        state: &state,
        route: &route,
        parts: &parts,
        bytes: &bytes,
        body: &mut parsed.body,
        received: &received,
        master: master.as_ref(),
    };
    let resolved = match builder.run().await {
        Ok(resolved) => resolved,
        Err(failure) => return Err(deny(parts, &bytes, parsed, failure, failure_response).await),
    };
    // Browser OAuth needs the resolved credential before HTTP admission.
    if parts.extensions.remove::<BrowserKey>().is_some() {
        return Ok(browser_request(parts, bytes, resolved));
    }
    Box::pin(finish(
        Finish {
            state: Arc::clone(&state),
            parts,
            bytes,
            parsed,
            token: resolved.token,
            context: resolved.context,
            project_principal: resolved.project_principal,
            route,
            received,
            master,
            failure_response,
        },
        scope,
    ))
    .await
}
fn browser_request(mut parts: Parts, bytes: Bytes, resolved: builder::Resolved) -> Request<Body> {
    parts.extensions.insert(resolved.token);
    Request::from_parts(parts, Body::from(bytes))
}
async fn receive_request(
    state: &Arc<ServerState>,
    request: Request<Body>,
) -> Result<(Parts, Bytes, Received, DeferredBody, String), Denied> {
    let limit = max_body_bytes(&request);
    let (parts, stream) = request.into_parts();
    let received = mark_received(&parts, state);
    let bytes = read_body(stream, limit)
        .await
        .map_err(|error| buffer_denied(&error, limit))?;
    let mut parsed = match parts.extensions.get::<PopulatedRequest>() {
        Some(populated) => populated.parsed.clone(),
        None => parsed_body(state, &parts, &bytes).await?,
    };
    let route = request_route(&parts);
    if parsed.parse_failure.is_none()
        && let Some(fields) = oauth_data(&route, parts.uri.query(), &parsed.body)
    {
        parsed.body = fields;
    }
    Ok((parts, bytes, received, parsed, route))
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
            otel_v2: false,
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
pub(crate) fn request_route(parts: &Parts) -> String {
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
pub(super) fn preflight(preflight: Preflight<'_>) -> Result<(), PolicyError> {
    let slot = &preflight.state.auth_request_policy;
    let content_length = header_text(preflight.headers, header::CONTENT_LENGTH.as_str());
    let forwarded_for = header_text(preflight.headers, "x-forwarded-for");
    let client = Context::map_current(|context| context.get::<JobClient>().cloned());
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
            client_host: client.as_ref().map(|held| held.0.as_str()),
        },
        body_safety: Some(safety),
    };
    policy::pre_db_read_auth_checks(&request, &slot.settings.current())
}

impl From<PolicyError> for StageFailure {
    fn from(error: PolicyError) -> Self {
        Self::AuthRequestPolicy(Box::new(error.into_proxy_exception()))
    }
}
pub(super) fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

// A handled budget refusal is already a proxy exception with the configured status.
fn job_failure(failure: AdmissionFailure) -> StageFailure {
    let exception = match failure {
        AdmissionFailure::Route(exception) => exception,
        AdmissionFailure::Handled(HandlerError::Rejected(raised)) => {
            Box::new(raised.failure.exception().clone())
        }
        AdmissionFailure::EndUser(error) => Box::new(
            as_proxy_exception(&from_central(*error))
                .exception()
                .clone(),
        ),
        other @ (AdmissionFailure::Model(_)
        | AdmissionFailure::Handled(HandlerError::Hook(_) | HandlerError::Identity(_))) => {
            tracing::error!(%other, "internal authorization failed");
            return StageFailure::Unhandled;
        }
    };
    StageFailure::AuthAdmission(exception)
}

// A recovered key needs the same network policy when the chat runner projects it later.
pub(crate) fn project_principal(
    state: &ServerState,
    token: &UserAPIKeyAuth,
    peer: Option<&str>,
    scheme: &str,
    headers: &HeaderMap,
) -> Result<AuthContext, ProjectionError> {
    let request = PrincipalRequest {
        peer,
        scheme,
        headers,
        trusted_proxy_ranges: state.trusted_network.settings.trusted_proxy_ranges.as_ref(),
    };
    state.virtual_key_auth.principal.project(&request, token)
}

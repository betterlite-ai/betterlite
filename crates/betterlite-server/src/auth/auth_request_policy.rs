use std::fmt;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{Request, header};
use betterlite_auth::auth_request_policy::ip::RequestProvenance;
use betterlite_auth::auth_request_policy::policy::{PreDbRequest, pre_db_read_auth_checks};
use betterlite_auth::auth_route_patterns::canonical::{
    RequestRouteSource, ScopeFields, get_request_route,
};
use betterlite_auth::request_body_safety::RequestBodySafety;
use betterlite_core::api::request_body::RequestBodyInput;

use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::auth_route_patterns::key_auth::WebSocketBody;
use crate::auth::request_body_safety::{CoreMetadata, request_model, request_object};
use crate::auth::route_match::decoded_route_path;
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;
use crate::state::auth_request_policy::Slot;

mod tests;

#[derive(Clone)]
pub struct AuthRequestPolicyStageInput {
    pub context: AuthContext,
    pub content_length: Option<String>,
    pub forwarded_for: Option<String>,
    pub client_host: Option<String>,
    pub route: String,
    pub content_type: Option<String>,
    pub body: Bytes,
    pub slot: Option<Slot>,
}

impl fmt::Debug for AuthRequestPolicyStageInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthRequestPolicyStageInput")
            .field("context", &self.context)
            .field("has_content_length", &self.content_length.is_some())
            .field("has_forwarded_for", &self.forwarded_for.is_some())
            .field("has_client_host", &self.client_host.is_some())
            .field("route", &self.route)
            .field("has_content_type", &self.content_type.is_some())
            .field("body_len", &self.body.len())
            .field("has_slot", &self.slot.is_some())
            .finish()
    }
}

pub(crate) fn stage_input(
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
    body: Option<&Bytes>,
) -> Result<StageInput, StageFailure> {
    let context = authenticated
        .cloned()
        .ok_or(AuthenticationFailure::Missing)?;
    Ok(StageInput::AuthRequestPolicy(Box::new(
        AuthRequestPolicyStageInput {
            context,
            content_length: header_value(request, header::CONTENT_LENGTH.as_str()),
            forwarded_for: header_value(request, "x-forwarded-for"),
            // The connection layer keeps the peer address to itself, so the forwarded header is the only client source.
            client_host: None,
            route: request_route(request),
            content_type: if request.extensions().get::<WebSocketBody>().is_some() {
                Some("application/json".to_owned())
            } else {
                header_value(request, header::CONTENT_TYPE.as_str())
            },
            body: body.cloned().unwrap_or_default(),
            slot: request
                .extensions()
                .get::<Arc<ServerState>>()
                .map(|state| state.auth_request_policy.clone()),
        },
    )))
}

fn header_value(request: &Request<Body>, name: &str) -> Option<String> {
    request
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn request_route(request: &Request<Body>) -> String {
    if request.extensions().get::<WebSocketBody>().is_some()
        && let Some(input) = request.extensions().get::<RequestBodyInput>()
    {
        return input.route_path.clone();
    }
    let decoded = decoded_route_path(request.uri().path());
    let raw_path = request.uri().path();
    let path = decoded.as_deref().unwrap_or(raw_path);
    get_request_route(&RequestRouteSource {
        scope: Ok(Some(ScopeFields {
            path: Some(path),
            app_root_path: None,
            root_path: None,
        })),
        url_path: path,
    })
}

pub(crate) fn run_stage(stage: &AuthRequestPolicyStageInput) -> Result<AuthContext, StageFailure> {
    let Some(slot) = &stage.slot else {
        return Ok(stage.context.clone());
    };
    let content_type = stage.content_type.as_deref().unwrap_or_default();
    let body = request_object(&stage.body, content_type);
    let model = body.as_ref().map_or("", request_model);
    let safety = body.as_ref().map(|object| RequestBodySafety {
        body: object,
        model,
        allow_client_side_credentials: slot.body_safety.settings.allow_client_side_credentials,
        allowed_hosts: &slot.body_safety.settings.allowed_hosts,
        grants: slot,
        metadata: &CoreMetadata,
        max_fallbacks: slot.body_safety.settings.max_fallbacks,
    });
    let request = PreDbRequest {
        content_length: stage.content_length.as_deref(),
        body: &stage.body,
        route: stage.route.as_str(),
        provenance: RequestProvenance {
            forwarded_for: stage.forwarded_for.as_deref(),
            client_host: stage.client_host.as_deref(),
        },
        body_safety: safety,
    };
    pre_db_read_auth_checks(&request, &slot.settings.current())
        .map_err(|error| StageFailure::AuthRequestPolicy(Box::new(error.into_proxy_exception())))?;
    Ok(stage.context.clone())
}

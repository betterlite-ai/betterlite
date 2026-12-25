use axum::Json;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::auth_key_validation::ValidationFailure;
use betterlite_auth::auth_request_models::catalog::CatalogError;
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::ProxyException;
use std::fmt::{self, Debug, Formatter};
use std::mem::discriminant;

use crate::auth::auth_identity::credential_stages::CredentialStage;
use crate::auth::auth_model_patterns::{ModelAccessRejection, rejection_response};
use crate::auth::body_buffering::BufferError;
use crate::error_body::denial_response;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::virtual_key_auth::Denied;

pub(crate) enum StageFailure {
    ResolvedKey(Box<ValidationFailure>),
    JwtKeys(Box<ProxyException>),
    JwtVerification(Box<ProxyException>),
    JwtTeamSelection(Box<ProxyException>),
    JwtDbTeams(Box<ProxyException>),
    Credential(CredentialStage, Box<ProxyException>),
    Authentication(Box<AuthenticationFailure>),
    KeyLookup(Box<ProxyException>),
    ModelAccess(Box<ModelAccessRejection>),
    AuthModelGrants(Box<ProxyException>),
    EntityModelAccess(Box<ProxyException>),
    TrustedNetwork(Box<ProxyException>),
    AuthHeaders(Box<ProxyException>),
    AuthRequestPolicy(Box<ProxyException>),
    ResourceGrants(Box<ProxyException>),
    Pricing(Box<ProxyException>),
    TagBudgets(Box<ProxyException>),
    RequestBodySafety(Box<ProxyException>),
    JwtPermissions(Box<ProxyException>),
    VirtualKeyRoutes(Box<ProxyException>),
    KeyBudgets(Box<ProxyException>),
    ModelBudgets(Box<ProxyException>),
    TeamBudgets(Box<ProxyException>),
    TenantBudgets(Box<ProxyException>),
    OrganizationRoutePolicy(Box<ProxyException>),
    AuthRoutePolicy(Box<ProxyException>),
    OrgLookup(Box<ProxyException>),
    EndUserIdentity(Box<ProxyException>),
    EndUsers(Box<ProxyException>),
    AuthPolicySupport(Box<ProxyException>),
    ModelGrants(Box<ProxyException>),
    AuthContextSources(Box<ProxyException>),
    OauthTokens(Box<ProxyException>),
    AuthCommonChecks(Box<ProxyException>),
    AuthAdmission(Box<ProxyException>),
    CentralAuthChecks(Box<ProxyException>),
    KeyContext(Box<ProxyException>),
    BudgetAdmissionHandoff(Box<ProxyException>),
    // the failure was already handled, or it was never one the client may see
    Unhandled,
}

impl Debug for StageFailure {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut failure = f.debug_struct("StageFailure");
        failure.field("kind", &discriminant(self));
        if let Self::Credential(stage, _) = self {
            failure.field("stage", stage);
        }
        failure.finish()
    }
}

impl From<AuthenticationFailure> for StageFailure {
    fn from(failure: AuthenticationFailure) -> Self {
        Self::Authentication(Box::new(failure))
    }
}

impl From<ModelAccessRejection> for StageFailure {
    fn from(rejection: ModelAccessRejection) -> Self {
        Self::ModelAccess(Box::new(rejection))
    }
}

// A failure no client may see: the same bare 500 LiteLLM's uncaught error handler answers.
const UNHANDLED_ERROR: (StatusCode, &str) =
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");

#[rustfmt::skip]
pub(crate) fn stage_failure_response(failure: &StageFailure) -> Response {
    match failure {
        StageFailure::ResolvedKey(failed) => denial_response(as_proxy_exception(&failed.source).exception()),
        StageFailure::Authentication(authentication) => authentication_error(authentication),
        StageFailure::ModelAccess(rejection) => rejection_response(rejection),
        StageFailure::KeyLookup(exception) | StageFailure::AuthModelGrants(exception)
        | StageFailure::JwtKeys(exception) | StageFailure::JwtVerification(exception)
        | StageFailure::JwtTeamSelection(exception) | StageFailure::JwtDbTeams(exception)
        | StageFailure::EntityModelAccess(exception) | StageFailure::AuthRequestPolicy(exception)
        | StageFailure::TrustedNetwork(exception) | StageFailure::AuthHeaders(exception)
        | StageFailure::ResourceGrants(exception) | StageFailure::Pricing(exception)
        | StageFailure::TagBudgets(exception) | StageFailure::RequestBodySafety(exception)
        | StageFailure::JwtPermissions(exception) | StageFailure::VirtualKeyRoutes(exception)
        | StageFailure::KeyBudgets(exception) | StageFailure::ModelBudgets(exception)
        | StageFailure::TeamBudgets(exception) | StageFailure::TenantBudgets(exception)
        | StageFailure::OrganizationRoutePolicy(exception) | StageFailure::AuthRoutePolicy(exception)
        | StageFailure::OrgLookup(exception) | StageFailure::EndUserIdentity(exception)
        | StageFailure::EndUsers(exception) | StageFailure::AuthPolicySupport(exception)
        | StageFailure::ModelGrants(exception) | StageFailure::AuthContextSources(exception)
        | StageFailure::OauthTokens(exception) | StageFailure::AuthCommonChecks(exception)
        | StageFailure::AuthAdmission(exception) | StageFailure::CentralAuthChecks(exception)
        | StageFailure::KeyContext(exception) | StageFailure::BudgetAdmissionHandoff(exception)
        | StageFailure::Credential(_, exception) => denial_response(exception),
        StageFailure::Unhandled => UNHANDLED_ERROR.into_response(),
    }
}

// the request model stages share one failure: the caller is known but the request names no model
pub(crate) fn request_model_failure(error: &CatalogError) -> StageFailure {
    tracing::debug!(error = %error, "the request model stage failed");
    StageFailure::from(AuthenticationFailure::Missing)
}

// the body stream itself failed, so there is nothing left to forward; the buffer rejection is a bare 400
pub(crate) fn unreadable_body_response() -> Response {
    let mut response = Response::new(Body::from("Failed to buffer the request body"));
    *response.status_mut() = StatusCode::BAD_REQUEST;
    response
}

// the same facts a route's JSON body limit answers: 413 invalid_request_error, param body, code request_too_large
pub(crate) fn body_too_large_response(observed: usize, limit: usize) -> Response {
    let error = ApiLimitError::JsonTooLarge { observed, limit };
    let fields = error.fields();
    let body = ErrorResponse {
        error: ErrorObject {
            message: error.to_string(),
            error_type: WireField::Text(fields.error_type.to_owned()),
            param: WireField::Text(fields.param.to_owned()),
            code: WireField::Text(fields.code.to_owned()),
        },
    };
    let status = StatusCode::from_u16(fields.status).unwrap_or(StatusCode::PAYLOAD_TOO_LARGE);
    (status, Json(body)).into_response()
}

// a body the auth read could not buffer is answered before any stage ran, so no failure rides along
pub(crate) fn buffer_denied(error: BufferError, limit: usize) -> Denied {
    let response = match error {
        BufferError::TooLarge { observed } => {
            tracing::debug!(
                observed,
                limit,
                "the request body exceeds the auth-time buffering bound"
            );
            body_too_large_response(observed, limit)
        }
        BufferError::Unreadable(reason) => {
            tracing::debug!(error = %reason, "the request body could not be buffered");
            unreadable_body_response()
        }
    };
    Denied {
        response: Box::new(response),
        failure: None,
    }
}

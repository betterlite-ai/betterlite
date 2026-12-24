use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::saml_assertion::error::SamlAssertionError;
use betterlite_auth::saml_provider::error::{SamlProviderError, UNAVAILABLE_DETAIL};
use betterlite_auth::saml_provider::verify::SamlVerificationError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use thiserror::Error;

use crate::oauth_callback::error::session_error;
use crate::password_login::error::rejection;
use crate::saml_entrypoints::error::{internal_error, provider_error_response};
use crate::scim_records::email::EmailError;
use crate::sso_browser_session::SessionError;
use crate::sso_login_entry::response::{detail, proxy_exception};
use crate::sso_return_targets::SsoReturnTargetError;

#[derive(Debug, Error)]
pub(super) enum AcsError {
    #[error("the SSO database is unavailable")]
    Database,
    #[error(
        "Master Key not set for Proxy. Set `LITELLM_MASTER_KEY` in .env or general_settings:master_key in config.yaml."
    )]
    MasterKey,
    #[error("the SAML callback body could not be read")]
    Body(#[source] axum::Error),
    #[error("Missing SAMLResponse in callback request.")]
    MissingResponse,
    #[error(transparent)]
    Settings(#[from] SamlProviderError),
    #[error(transparent)]
    Assertion(#[from] SamlAssertionError),
    #[error(transparent)]
    Verify(#[from] SamlVerificationError),
    #[error("SAML assertion contained an invalid subject or email: {0}")]
    Email(#[from] EmailError),
    #[error(transparent)]
    ReturnTo(#[from] SsoReturnTargetError),
    #[error("dashboard login failed")]
    Session(#[from] SessionError),
}

impl IntoResponse for AcsError {
    fn into_response(self) -> Response {
        let message = self.to_string();
        match self {
            Self::Database => detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                CommonProxyErrors::DbNotConnectedError.as_str(),
            ),
            Self::MasterKey => proxy_exception(&rejection(500, "master_key", &message)),
            Self::Body(_) => internal_error(),
            Self::MissingResponse => detail(StatusCode::BAD_REQUEST, &message),
            Self::Settings(error) => provider_error_response(&error),
            Self::Assertion(error) => assertion_error(&error),
            Self::Email(_) => detail(StatusCode::UNAUTHORIZED, &message),
            Self::Verify(error) => verify_error(&error),
            // _validate_return_to's HTTPException reaches the browser with its own detail
            Self::ReturnTo(_) => detail(StatusCode::BAD_REQUEST, &message),
            Self::Session(error) => session_error(error),
        }
    }
}

fn assertion_error(error: &SamlAssertionError) -> Response {
    let message = error.to_string();
    match error {
        SamlAssertionError::TooLarge => detail(StatusCode::PAYLOAD_TOO_LARGE, &message),
        // base64.b64decode raises inside process_response, before the toolkit validates anything
        SamlAssertionError::Base64 => detail(
            StatusCode::UNAUTHORIZED,
            &format!("Could not process SAML response: {message}"),
        ),
        SamlAssertionError::UnknownRequest
        | SamlAssertionError::NotBound
        | SamlAssertionError::UnsolicitedDisabled
        | SamlAssertionError::UnsolicitedWithoutRedis
        | SamlAssertionError::MissingAssertionId
        | SamlAssertionError::Replayed
        | SamlAssertionError::MissingEmail
        | SamlAssertionError::MissingSubject => detail(StatusCode::UNAUTHORIZED, &message),
    }
}

// process_response raises on a document it cannot read; every other toolkit failure is an is_valid error
fn verify_error(error: &SamlVerificationError) -> Response {
    if matches!(error, SamlVerificationError::Unavailable) {
        return detail(StatusCode::NOT_IMPLEMENTED, UNAVAILABLE_DETAIL);
    }
    // the rejection names the failed check, as python3-saml's get_last_error_reason does
    if let SamlVerificationError::Rejected(reason) = error {
        return detail(
            StatusCode::UNAUTHORIZED,
            &format!("SAML authentication failed: {reason}"),
        );
    }
    let unreadable = matches!(
        error,
        SamlVerificationError::Xml(_) | SamlVerificationError::Utf8(_)
    );
    let prefix = if unreadable {
        "Could not process SAML response"
    } else {
        "SAML authentication failed"
    };
    detail(StatusCode::UNAUTHORIZED, &format!("{prefix}: {error}"))
}

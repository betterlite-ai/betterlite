use super::cli::CompletionError;
use crate::cli_login_flow::error::LoginError;
use crate::generic_sso_callback::failure::GenericSsoError;
use crate::google_sso::GoogleSsoError;
use crate::login_routes::error::RouteError;
use crate::microsoft_login::error::MicrosoftLoginError;
use crate::password_login::error::rejection;
use crate::saml_entrypoints::error::internal_error;
use crate::sso_browser_session::SessionError;
use crate::sso_login_entry::response::{detail, oauth_shape, proxy_exception};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_error::proxy_exception::ProxyException;
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub(super) enum CallbackError {
    #[error(transparent)]
    Flow(#[from] LoginError),
    #[error(transparent)]
    Cli(#[from] CompletionError),
    #[error("the SSO database is unavailable")]
    Database,
    #[error("a master key is required for dashboard login")]
    MasterKey,
    #[error("Result not returned by SSO provider.")]
    NoIdentity,
    #[error("Google login failed")]
    Google(#[from] GoogleSsoError),
    #[error("Microsoft login failed")]
    Microsoft(#[from] MicrosoftLoginError),
    #[error("SSO login failed")]
    Generic(#[from] GenericSsoError),
    #[error("dashboard login failed")]
    Session(#[from] SessionError),
}

impl IntoResponse for CallbackError {
    fn into_response(self) -> Response {
        let message = self.to_string();
        match self {
            Self::Flow(error) => error.into_response(),
            Self::Cli(_) => detail(StatusCode::INTERNAL_SERVER_ERROR, &message),
            Self::Database => detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                CommonProxyErrors::DbNotConnectedError.as_str(),
            ),
            Self::MasterKey => proxy_exception(&rejection(500, "master_key", &message)),
            Self::NoIdentity => detail(StatusCode::UNAUTHORIZED, &message),
            Self::Google(error) => oauth_shape(error.response(), &message),
            Self::Microsoft(error) => oauth_shape(error.response(), &message),
            Self::Generic(error) => {
                let shape = error.response();
                proxy_exception(&ProxyException {
                    message,
                    error_type: shape.error_type.to_string(),
                    param: shape.param,
                    code: shape.code,
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                })
            }
            Self::Session(error) => session_error(error),
        }
    }
}

pub(crate) fn session_error(error: SessionError) -> Response {
    match error {
        SessionError::Denied(denial) => proxy_exception(&denial),
        SessionError::Credential(login) => RouteError::Login(*login).into_response(),
        SessionError::Enrollment(failure) => detail(
            StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            &failure.message,
        ),
        SessionError::Redirect(target) if target.response().status == 400 => {
            detail(StatusCode::BAD_REQUEST, "Invalid return target")
        }
        SessionError::Redirect(_)
        | SessionError::Hook(_)
        | SessionError::NoValues
        | SessionError::Budget(_)
        | SessionError::Sync(_)
        | SessionError::Promotion(_)
        | SessionError::Signing(_) => internal_error(),
    }
}

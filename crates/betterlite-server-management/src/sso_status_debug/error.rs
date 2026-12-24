use crate::generic_sso_callback::failure::GenericSsoError;
use crate::google_sso::GoogleSsoError;
use crate::microsoft_login::error::MicrosoftLoginError;
use crate::saml_entrypoints::error::internal_error;
use crate::sso_login_entry::response::{oauth_shape, proxy_exception};
use axum::response::{IntoResponse, Response};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::analytics::python::FormatError;
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SsoDebugError {
    #[error(transparent)]
    Google(#[from] GoogleSsoError),
    #[error(transparent)]
    Microsoft(#[from] MicrosoftLoginError),
    #[error(transparent)]
    Generic(#[from] GenericSsoError),
    #[error("could not serialize SSO diagnostics")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Format(#[from] FormatError),
}

impl IntoResponse for SsoDebugError {
    fn into_response(self) -> Response {
        match &self {
            Self::Google(error) => oauth_shape(error.response(), &error.to_string()),
            Self::Microsoft(error) => oauth_shape(error.response(), &error.to_string()),
            Self::Generic(error) => {
                let shape = error.response();
                proxy_exception(&ProxyException {
                    message: error.to_string(),
                    error_type: shape.error_type.to_string(),
                    param: shape.param,
                    code: shape.code,
                    openai_code: None,
                    headers: BTreeMap::new(),
                    provider_specific_fields: BTreeMap::new(),
                })
            }
            Self::Json(_) | Self::Format(_) => internal_error(),
        }
    }
}

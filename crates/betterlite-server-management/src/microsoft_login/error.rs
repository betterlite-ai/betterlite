use betterlite_auth::oauth_client::error::{OAuthClientError, OAuthErrorResponse};
use betterlite_auth::oauth_client::microsoft::MicrosoftClientError;
use betterlite_config::sections::microsoft_sso::TENANT_ENV;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MicrosoftLoginError {
    #[error(transparent)]
    Configuration(#[from] MicrosoftClientError),
    #[error("MICROSOFT_TENANT must be configured")]
    MissingTenant,
    #[error(transparent)]
    Exchange(#[from] OAuthClientError),
    #[error("Microsoft profile field '{field}' must be a string")]
    ProfileField { field: String },
}

impl MicrosoftLoginError {
    #[must_use]
    pub const fn response(&self) -> OAuthErrorResponse {
        match self {
            Self::Configuration(error) => error.response(),
            Self::Exchange(error) => error.response(),
            Self::MissingTenant => OAuthErrorResponse {
                status: 500,
                error_type: ProxyErrorTypes::AuthError,
                param: Some(TENANT_ENV),
                code: "500",
            },
            Self::ProfileField { .. } => OAuthErrorResponse {
                status: 503,
                error_type: ProxyErrorTypes::AuthProviderUnavailable,
                param: Some("userinfo"),
                code: "503",
            },
        }
    }
}

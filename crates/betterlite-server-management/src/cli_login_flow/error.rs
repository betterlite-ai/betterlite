use crate::saml_entrypoints::error::internal_error;
use crate::sso_login_entry::response::detail;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_cache::backend::BackendError;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use std::str::Utf8Error;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LoginError {
    #[error(
        "Your litellm CLI is out of date and uses a login flow this proxy no longer supports. Upgrade it with `pip install -U 'litellm[proxy]'` and run `lite login` again."
    )]
    Legacy,
    #[error("Invalid CLI login session id")]
    InvalidId,
    #[error(
        "CLI login session not found or expired. Run `lite login` again. If this happens immediately after starting a login, the proxy is likely running multiple replicas without a shared cache; configure a Redis cache so every replica can see the login session."
    )]
    Expired,
    #[error("CLI login is not ready")]
    NotReady,
    #[error("Invalid verification code")]
    InvalidCode,
    #[error("Too many CLI login attempts. Try again later.")]
    Throttled,
    #[error("CLI login form is not UTF-8")]
    Encoding(#[from] Utf8Error),
    #[error("CLI login cache is unavailable")]
    Unavailable,
    #[error("CLI login cache circuit open")]
    Circuit,
    #[error("CLI login random generation failed")]
    Random(#[from] getrandom::Error),
    #[error("CLI login cache document is invalid")]
    Json(#[from] serde_json::Error),
    #[error("CLI login counter failed")]
    Counter(#[from] BackendError),
    #[error("CLI login storage failed")]
    Memory(#[from] CacheError),
    #[error("CLI login Redis access failed")]
    Redis(#[from] RedisCacheError),
    #[error("CLI login Redis write failed")]
    Write(#[from] RedisCacheValuesError),
}

impl IntoResponse for LoginError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Throttled => StatusCode::TOO_MANY_REQUESTS,
            Self::InvalidId
            | Self::Legacy
            | Self::Expired
            | Self::NotReady
            | Self::InvalidCode
            | Self::Encoding(_) => StatusCode::BAD_REQUEST,
            Self::Unavailable
            | Self::Random(_)
            | Self::Json(_)
            | Self::Counter(_)
            | Self::Memory(_)
            | Self::Circuit
            | Self::Redis(_)
            | Self::Write(_) => return internal_error(),
        };
        detail(status, &self.to_string())
    }
}

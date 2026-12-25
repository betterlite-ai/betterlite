use crate::login_throttle::error::LoginThrottleError;
use crate::ui_session_token::UiSessionTokenError;
use crate::ui_sessions::error::UiSessionError;
use crate::user_update::error::UserUpdateError;
use betterlite_auth::session_token_codec::builders::SessionTokenError;
use betterlite_config::loader::ConfigError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use jsonwebtoken::errors::Error as JwtError;
use serde_json::Error as JsonError;
use std::collections::BTreeMap;
use tokio_postgres::Error as PostgresError;

#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    #[error("the signed cookie could not be decoded")]
    Jwt(#[source] JwtError),
    #[error("the login configuration is invalid")]
    Configuration(#[source] Box<ConfigError>),
    #[error("the login database is unavailable")]
    Database(#[from] DbError),
    #[error("the login user could not be read")]
    Lookup(#[from] DbError<RowDecodeError>),
    #[error("the login user write failed")]
    Write(#[from] PostgresError),
    #[error(transparent)]
    Proxy(#[from] Box<ProxyException>),
    #[error("login throttling failed")]
    Throttle(#[from] LoginThrottleError),
    #[error("login storage failed")]
    Store(#[from] UiSessionError),
    #[error("administrator update failed")]
    User(#[from] UserUpdateError),
    #[error("UI cookie signing failed")]
    Cookie(#[from] UiSessionTokenError),
    #[error("experimental session creation failed")]
    Experimental(#[from] SessionTokenError),
    #[error("login data could not be represented")]
    Data(#[from] JsonError),
}

#[must_use]
pub fn rejection(status: i64, param: &str, message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: "auth_error".to_owned(),
        param: Some(param.to_owned()),
        code: ExceptionCode::Status(status),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

impl From<ProxyException> for LoginError {
    fn from(error: ProxyException) -> Self {
        Self::Proxy(Box::new(error))
    }
}

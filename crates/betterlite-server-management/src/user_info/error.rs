use std::collections::BTreeMap;

use betterlite_db::table_ops::rows::RowError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::user_info::source::UserInfoStoreError;

pub const DATABASE_NOT_CONNECTED_V1: &str = "Database not connected. Connect a database to your proxy - https://docs.litellm.ai/docs/simple_proxy#managing-auth---virtual-keys";
pub const DATABASE_NOT_CONNECTED_V2: &str = CommonProxyErrors::DbNotConnectedError.as_str();

const ERROR_TYPE: &str = "internal_server_error";
const STATUS_FORBIDDEN: i64 = 403;
const STATUS_NOT_FOUND: i64 = 404;
const STATUS_BAD_REQUEST: i64 = 400;
const STATUS_INTERNAL: i64 = 500;

// Every variant is the exception LiteLLM's handler caught, rendered as handle_exception_on_proxy would.
#[derive(Debug, thiserror::Error)]
pub enum UserInfoError {
    #[error(
        "key not allowed to access this user's info. user_id={user_id}, key's user_id={caller}"
    )]
    Forbidden { user_id: String, caller: String },
    #[error("User {user_id} not found")]
    UserNotFound { user_id: String },
    #[error("User not found: {user_id}")]
    UserNotFoundV2 { user_id: String },
    #[error(
        "user_id is required. Either pass it as a query parameter or authenticate with a user-bound key."
    )]
    UserIdRequired,
    #[error("{0}")]
    DatabaseNotConnectedV1(&'static str),
    #[error("{0}")]
    DatabaseNotConnectedV2(&'static str),
    #[error(transparent)]
    Store(#[from] UserInfoStoreError),
    #[error("{0}")]
    TeamService(String),
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Row(#[from] RowError),
    #[error("{0}")]
    Build(String),
    #[error("{0}")]
    Caller(String),
}

impl UserInfoError {
    // The status an HTTPException carries; None marks the ordinary exceptions LiteLLM reports with 500.
    #[must_use]
    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::Forbidden { .. } => Some(403),
            Self::UserNotFound { .. } | Self::UserNotFoundV2 { .. } => Some(404),
            Self::UserIdRequired => Some(400),
            Self::DatabaseNotConnectedV2(_) => Some(500),
            Self::DatabaseNotConnectedV1(_)
            | Self::Store(_)
            | Self::TeamService(_)
            | Self::Usage(_)
            | Self::Row(_)
            | Self::Build(_)
            | Self::Caller(_) => None,
        }
    }

    #[must_use]
    pub fn proxy_exception(&self) -> ProxyException {
        match self {
            Self::Forbidden { .. } => http_exception(STATUS_FORBIDDEN, self.to_string()),
            Self::UserNotFound { .. } | Self::UserNotFoundV2 { .. } => {
                http_exception(STATUS_NOT_FOUND, self.to_string())
            }
            Self::UserIdRequired => http_exception(STATUS_BAD_REQUEST, self.to_string()),
            Self::DatabaseNotConnectedV2(text) => {
                http_exception(STATUS_INTERNAL, (*text).to_owned())
            }
            Self::DatabaseNotConnectedV1(text) => ordinary_exception((*text).to_owned()),
            Self::Store(_)
            | Self::TeamService(_)
            | Self::Usage(_)
            | Self::Row(_)
            | Self::Build(_)
            | Self::Caller(_) => ordinary_exception(self.to_string()),
        }
    }
}

fn http_exception(status: i64, message: String) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: String::from(ERROR_TYPE),
        param: None,
        code: ExceptionCode::Status(status),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

fn ordinary_exception(message: String) -> ProxyException {
    http_exception(STATUS_INTERNAL, message)
}

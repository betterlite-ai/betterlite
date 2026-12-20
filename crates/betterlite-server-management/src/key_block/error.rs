use std::collections::BTreeMap;
use std::convert::Infallible;

use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use betterlite_db::key_repository::TokenRepositoryError;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::key_repository::table::TokenTableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::audit_events::record::AuditRecordError;
use betterlite_server_base::team_access::error::TeamAccessError;

use crate::key_patch_fields::error::KeyPatchError;

// Every failure a block route can raise, kept in the class LiteLLM raises it in.
#[derive(Debug, thiserror::Error)]
pub enum KeyBlockError {
    // the source raises a plain Exception carrying CommonProxyErrors.db_not_connected_error
    #[error("{0}")]
    NoDatabase(String),
    // ProxyException(400, bad_request_error, param key)
    #[error("the key is not a valid API key")]
    InvalidKeyFormat,
    // HTTPException(404, detail={"error": <text>}) from the access check
    #[error("no key matches {hash}")]
    AccessKeyNotFound { hash: String },
    // HTTPException(403, detail={"error": <text>})
    #[error(
        "calling {route} needs a proxy admin, a team admin, or an org admin; user_role={user_role}, user_id={user_id}"
    )]
    Forbidden {
        route: String,
        user_role: String,
        user_id: String,
    },
    // ProxyException(404, not_found_error, param key) after the access check
    #[error("the key does not exist")]
    MissingKey,
    // ProxyException(500, internal_server_error, param "None")
    #[error("the key health check failed: {message}")]
    HealthFailed { message: String },
    #[error(transparent)]
    TeamLookup(#[from] Box<TeamLookupError>),
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error(transparent)]
    Audit(#[from] AuditRecordError),
    #[error("the key row could not be read or written")]
    Database(#[source] DbError),
    #[error("the key table is unavailable")]
    Table(#[source] TokenRepositoryError<Infallible>),
    #[error("the key query failed")]
    Keys(#[source] TokenTableError),
    #[error("the key row did not decode")]
    Decode(#[source] TokenDecodeError),
    #[error("the key row update could not be built")]
    Patch(#[source] KeyPatchError),
    #[error("the key row could not be serialized")]
    Encode(#[source] serde_json::Error),
    // the route could not read the caller off the resolved key
    #[error(transparent)]
    Caller(serde_json::Error),
}

// the three exception classes FastAPI renders differently
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExceptionClass {
    Proxy,
    Http,
    Plain,
}

impl KeyBlockError {
    // the ProxyException the endpoint raises itself, if this failure is one
    #[must_use]
    pub fn proxy_exception(&self) -> Option<ProxyException> {
        match self {
            Self::InvalidKeyFormat => Some(proxy_exception(
                400_i64,
                self.to_string(),
                ProxyErrorTypes::BadRequestError,
                Some(String::from("key")),
            )),
            Self::MissingKey => Some(proxy_exception(
                404_i64,
                self.to_string(),
                ProxyErrorTypes::NotFoundError,
                Some(String::from("key")),
            )),
            Self::HealthFailed { .. } => Some(proxy_exception(
                500_i64,
                self.to_string(),
                ProxyErrorTypes::InternalServerError,
                Some(String::from("None")),
            )),
            Self::NoDatabase(_)
            | Self::AccessKeyNotFound { .. }
            | Self::Forbidden { .. }
            | Self::TeamLookup(_)
            | Self::Access(_)
            | Self::Audit(_)
            | Self::Database(_)
            | Self::Table(_)
            | Self::Keys(_)
            | Self::Decode(_)
            | Self::Patch(_)
            | Self::Encode(_)
            | Self::Caller(_) => None,
        }
    }

    // an HTTPException's status and whether its detail is the {"error": ...} object
    #[must_use]
    pub fn http(&self) -> Option<(u16, bool)> {
        if let Self::AccessKeyNotFound { .. } = self {
            return Some((404_u16, true));
        }
        if let Self::Forbidden { .. } = self {
            return Some((403_u16, true));
        }
        if let Self::TeamLookup(error) = self {
            return error
                .http()
                .map(|(status, detail)| (status, matches!(detail, Detail::Error)));
        }
        None
    }

    #[must_use]
    pub fn class(&self) -> ExceptionClass {
        if self.proxy_exception().is_some() {
            ExceptionClass::Proxy
        } else if self.http().is_some() {
            ExceptionClass::Http
        } else {
            ExceptionClass::Plain
        }
    }
}

fn proxy_exception(
    status: i64,
    message: String,
    error_type: ProxyErrorTypes,
    param: Option<String>,
) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: error_type.to_string(),
        param,
        code: ExceptionCode::Status(status),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

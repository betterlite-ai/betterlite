use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::team_access::error::TeamAccessError;

use crate::team_callback_policy::error::{ErrorDetail, HttpFailure, TeamCallbackError};
use crate::team_logging_controls::store::TeamLoggingStoreError;

#[derive(Debug, thiserror::Error)]
pub enum TeamLoggingError {
    #[error(transparent)]
    Callback(#[from] TeamCallbackError),
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error(transparent)]
    Store(#[from] TeamLoggingStoreError),
    #[error(transparent)]
    Record(#[from] TeamRecordError),
    #[error("the stored team metadata is not an object")]
    NotMetadataObject,
    #[error("the team metadata cannot be converted")]
    Metadata {
        #[source]
        source: serde_json::Error,
    },
    #[error("the caller identity cannot be read")]
    Caller {
        #[source]
        source: serde_json::Error,
    },
    #[error("the management default auth could not be built")]
    DefaultAuth {
        #[source]
        source: AuthError,
    },
}

// How FastAPI would have surfaced the exception: an HTTPException body, or the ProxyException envelope
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamLoggingFailure {
    Detail(HttpFailure),
    Proxy(ProxyException),
}

impl TeamLoggingError {
    #[must_use]
    pub fn failure(&self) -> TeamLoggingFailure {
        match self {
            Self::Callback(error) => match error.failure() {
                Some(http) => TeamLoggingFailure::Detail(http),
                None => internal_error(self),
            },
            Self::Access(error) => match error.proxy_exception() {
                Some(exception) => TeamLoggingFailure::Proxy(exception),
                None => access_status(error).map_or_else(
                    || internal_error(self),
                    |status| {
                        TeamLoggingFailure::Detail(HttpFailure {
                            status,
                            detail: ErrorDetail::Text(error.to_string()),
                        })
                    },
                ),
            },
            Self::Store(TeamLoggingStoreError::RaisedHttp(http)) => {
                TeamLoggingFailure::Detail(http.clone())
            }
            Self::Store(TeamLoggingStoreError::Raised(exception)) => {
                TeamLoggingFailure::Proxy(exception.clone())
            }
            Self::Store(
                TeamLoggingStoreError::Read(_)
                | TeamLoggingStoreError::Write(_)
                | TeamLoggingStoreError::Failed { .. },
            )
            | Self::Record(_)
            | Self::NotMetadataObject
            | Self::Metadata { .. }
            | Self::Caller { .. }
            | Self::DefaultAuth { .. } => internal_error(self),
        }
    }
}

fn access_status(error: &TeamAccessError) -> Option<StatusCode> {
    error
        .status()
        .and_then(|status| u16::try_from(status).ok())
        .and_then(|status| StatusCode::from_u16(status).ok())
}

// the endpoint's except block: anything else logs and becomes a 500 internal_server_error, param "None"
fn internal_error(error: &TeamLoggingError) -> TeamLoggingFailure {
    TeamLoggingFailure::Proxy(ProxyException::new(ProxyExceptionInit {
        message: format!("Internal Server Error, {error}"),
        error_type: ProxyErrorTypes::InternalServerError.to_string(),
        param: Some("None".to_owned()),
        code: ExceptionCode::Status(500),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}

impl TeamLoggingFailure {
    // the exception class LiteLLM hands its failure span
    #[must_use]
    pub const fn class_name(&self) -> &'static str {
        match self {
            Self::Detail(_) => "HTTPException",
            Self::Proxy(_) => "ProxyException",
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Detail(http) => match &http.detail {
                ErrorDetail::Error { error } => error,
                ErrorDetail::Text(text) => text,
            },
            Self::Proxy(exception) => &exception.message,
        }
    }

    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Detail(http) => Some(http.status.as_u16()),
            Self::Proxy(exception) => exception.code.parse::<u16>().ok(),
        }
    }
}

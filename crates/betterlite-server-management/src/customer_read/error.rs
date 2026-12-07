use std::collections::BTreeMap;

use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::organization_activity::DailyActivityFailure;

const END_USER_ID_FIELD: &str = "end_user_id";
const NOT_FOUND_TYPE: &str = "not_found";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the customer read failed")]
    Read(#[source] DbError),
    #[error("the stored customer row is not a readable record")]
    Decode(#[source] serde_json::Error),
    #[error("the end-user alias read failed")]
    Aliases(#[source] DbError<AliasRowError>),
}

#[derive(Debug, thiserror::Error)]
pub enum AliasRowError {
    #[error("the stored alias row column could not be read")]
    Column(#[source] DriverError),
    #[error("the stored alias row is not a readable record")]
    Record(#[source] serde_json::Error),
}

// The exception both read endpoints' try/except hands handle_exception_on_proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CustomerCaught {
    Http {
        status_code: u16,
        detail: String,
    },
    Proxy(ProxyException),
    Failure {
        message: String,
        status_code: Option<u16>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum CustomerReadError {
    #[error("the customer database is not connected")]
    DatabaseNotConnected { status: u16 },
    #[error("Admin-only endpoint. Your user role={role}")]
    AdminOnly { role: String },
    #[error("End User Id={end_user_id} does not exist in db")]
    MissingEndUser { end_user_id: String },
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl CustomerReadError {
    #[must_use]
    pub fn caught(&self) -> CustomerCaught {
        match self {
            Self::DatabaseNotConnected { status } => CustomerCaught::Http {
                status_code: *status,
                detail: CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
            },
            Self::AdminOnly { .. } => CustomerCaught::Http {
                status_code: 401,
                detail: self.to_string(),
            },
            Self::MissingEndUser { end_user_id } => {
                CustomerCaught::Proxy(missing_end_user(end_user_id))
            }
            Self::Store(error) => CustomerCaught::Failure {
                message: error.to_string(),
                status_code: None,
            },
        }
    }
}

// LiteLLM raises this inside the try, so the except block maps it through unchanged.
fn missing_end_user(end_user_id: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: format!("End User Id={end_user_id} does not exist in db"),
        error_type: NOT_FOUND_TYPE.to_owned(),
        param: Some(END_USER_ID_FIELD.to_owned()),
        code: ExceptionCode::Status(404),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

#[derive(Debug, thiserror::Error)]
pub enum CustomerActivityError {
    #[error("Admin-only endpoint. Your user role={role}")]
    AdminOnly { role: String },
    #[error("the customer database is not connected")]
    DatabaseNotConnected,
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Activity(#[from] DailyActivityFailure),
}

impl CustomerActivityError {
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::AdminOnly { .. } => 401,
            Self::DatabaseNotConnected | Self::Store(_) => 500,
            Self::Activity(DailyActivityFailure::InvalidDate { .. }) => 400,
            Self::Activity(DailyActivityFailure::Failed { .. }) => 500,
        }
    }

    // the detail.error text, or None for the generic 500 envelope of LiteLLM's unhandled handler
    #[must_use]
    pub fn detail_message(&self) -> Option<String> {
        match self {
            Self::AdminOnly { .. } => Some(self.to_string()),
            Self::DatabaseNotConnected => {
                Some(CommonProxyErrors::DbNotConnectedError.as_str().to_owned())
            }
            Self::Store(_) => None,
            Self::Activity(DailyActivityFailure::InvalidDate { reason }) => Some(reason.clone()),
            Self::Activity(DailyActivityFailure::Failed { message }) => {
                Some(format!("Failed to fetch analytics: {message}"))
            }
        }
    }
}

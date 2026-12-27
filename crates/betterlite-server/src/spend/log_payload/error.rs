use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::database_availability::classification::STALE_PLAN_MARKER;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{
    DbError as DatabaseFault, ErrorType, is_database_transport_error,
};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_logging::callback_logger::error::LoggerError;
use deadpool_postgres::PoolError;

use super::dates::DetailDateError;
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::error_handlers::request::ErrorRequest;
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};
use crate::management_admins::ports::TeamReadError;
use crate::spend::totals::responses::detail_error;
use crate::spend::visibility::error::VisibilityError;

#[derive(Debug, thiserror::Error)]
pub enum LogPayloadError {
    #[error(
        "Cannot authorize spend log access without a database connection. Connect a database or use a proxy admin key."
    )]
    NoDatabase,
    #[error(transparent)]
    Visibility(#[from] VisibilityError),
    #[error("the caller's identity could not be read")]
    Caller(#[source] serde_json::Error),
    #[error("a spend log detail date could not be read")]
    Dates(#[from] DetailDateError),
    #[error("a logging callback could not read the request payload")]
    Callback(#[source] LoggerError),
}

impl LogPayloadError {
    pub(super) fn response(self, parts: &Parts, notices: &BugReportNotices) -> Response {
        let exception_type = match self {
            Self::NoDatabase => return detail_error(StatusCode::FORBIDDEN, &self.to_string()),
            Self::Visibility(refused @ VisibilityError::Forbidden { .. }) => {
                return refused.into_response();
            }
            Self::Dates(_) => "ValueError",
            Self::Visibility(_) | Self::Caller(_) | Self::Callback(_) => "Exception",
        };
        let outage = self.native_error().and_then(database_outage);
        let request = ErrorRequest {
            method: &parts.method,
            path: parts.uri.path(),
            headers: &parts.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices,
            include_call_id_in_error_body: false,
        };
        unhandled_error_response(
            request,
            &UnhandledFailure {
                exception_type,
                message: &self.to_string(),
                cause: Some(match &outage {
                    Some(fault) => fault,
                    None => &self,
                }),
            },
        )
    }

    fn native_error(&self) -> Option<&DbError> {
        let Self::Visibility(error) = self else {
            return None;
        };
        match error {
            VisibilityError::Database(source) => Some(source),
            VisibilityError::Team(team) => match team.as_ref() {
                TeamQueryError::Database { source } => Some(source),
                TeamQueryError::Record { .. } => None,
            },
            VisibilityError::TeamList(teams) => match teams.as_ref() {
                TeamReadError::Database(source) => Some(source),
                TeamReadError::Record(_) => None,
            },
            VisibilityError::Forbidden { .. }
            | VisibilityError::TeamRecord(_)
            | VisibilityError::Users(_) => None,
        }
    }
}

pub(super) fn database_outage(native: &DbError) -> Option<DatabaseFault> {
    let mut fault = DatabaseFault {
        error_type: ErrorType::Connect,
        message: String::new(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    };
    if is_native_transport_error(native) {
        return Some(fault);
    }
    let driver = match native {
        DbError::SqlState { source, .. }
        | DbError::Backend { source }
        | DbError::UniqueViolation { source, .. } => &source.driver,
        DbError::Pool { source } => {
            let PoolError::Backend(driver) = &source.driver else {
                return None;
            };
            driver
        }
        DbError::NoDbConnected | DbError::InvalidRecord { .. } | DbError::CreateNull => {
            return None;
        }
    };
    // PostgreSQL diagnostics can include row values. Only the outage category or stale-plan marker may leave here.
    fault.error_type = ErrorType::RawQuery;
    fault.message = driver.as_db_error()?.message().to_ascii_lowercase();
    fault.message = if fault.message.contains(STALE_PLAN_MARKER) {
        STALE_PLAN_MARKER.to_owned()
    } else if is_database_transport_error(&fault) {
        fault.error_type = ErrorType::Read;
        String::new()
    } else {
        return None;
    };
    Some(fault)
}

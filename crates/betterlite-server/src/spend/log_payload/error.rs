use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError as DatabaseFault, ErrorType};
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_logging::callback_logger::error::LoggerError;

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
        let outage = self.transport_fault();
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

    fn transport_fault(&self) -> Option<DatabaseFault> {
        let Self::Visibility(error) = self else {
            return None;
        };
        let native = match error {
            VisibilityError::Database(source) => source.as_ref(),
            VisibilityError::Team(team) => {
                let TeamQueryError::Database { source } = team.as_ref() else {
                    return None;
                };
                source
            }
            VisibilityError::TeamList(teams) => {
                let TeamReadError::Database(source) = teams.as_ref() else {
                    return None;
                };
                source
            }
            VisibilityError::Forbidden { .. }
            | VisibilityError::TeamRecord(_)
            | VisibilityError::Users(_) => return None,
        };
        is_native_transport_error(native).then(|| DatabaseFault {
            error_type: ErrorType::Connect,
            message: native.to_string(),
            code: None,
            meta_code: None,
            traceback_modules: Vec::new(),
            cause: None,
        })
    }
}

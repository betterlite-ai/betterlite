use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_logging::callback_logger::error::LoggerError;

use super::dates::DetailDateError;
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::error_handlers::request::ErrorRequest;
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};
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
            Self::Visibility(refused) => return refused.into_response(),
            Self::Dates(_) => "ValueError",
            Self::Caller(_) | Self::Callback(_) => "Exception",
        };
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
                cause: Some(&self),
            },
        )
    }
}

use std::num::TryFromIntError;
use std::panic::Location;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::database_availability::classification::STALE_PLAN_MARKER;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError as DatabaseFault, ErrorType};
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_error::envelope::DetailBody;
use betterlite_server_guardrails::guardrails::usage_projections::window::UsageWindowError;
use chrono::ParseError;
use http::{StatusCode, request::Parts};
use tokio_postgres::Error as QueryError;

use super::Dashboard;
use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::error_body::denial_response;
use crate::error_handlers::request::ErrorRequest;
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};

#[derive(Debug, thiserror::Error)]
pub(super) enum UsageError {
    #[error("Prisma client not initialized")]
    Unavailable,
    #[error("Guardrail not found")]
    Unknown,
    #[error(transparent)]
    Window(#[from] UsageWindowError),
    #[error("{0}")]
    Database(#[from] DbError),
    #[error("{0}")]
    Query(#[from] QueryError),
    #[error("{0}")]
    Date(#[from] ParseError),
    #[error("{0}")]
    Size(#[from] TryFromIntError),
    #[error("invalid ISO date for {0}")]
    LogDate(&'static str),
}

impl UsageError {
    const fn http_status(&self) -> Option<StatusCode> {
        match self {
            Self::Window(error) => Some(error.status_code()),
            Self::Unknown => Some(StatusCode::NOT_FOUND),
            Self::Unavailable => Some(StatusCode::INTERNAL_SERVER_ERROR),
            Self::Database(_)
            | Self::Query(_)
            | Self::Date(_)
            | Self::LogDate(_)
            | Self::Size(_) => None,
        }
    }

    pub(super) fn response(self, state: &Dashboard, parts: &Parts) -> Response {
        let detail = self.to_string();
        if let Some(status) = self.http_status() {
            return (status, Json(DetailBody { detail })).into_response();
        }
        let settings = &state.server.config.sections.error_body_call_id;
        let request = ErrorRequest {
            method: &parts.method,
            path: parts.uri.path(),
            headers: &parts.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: state.server.proxy_diagnostics.notices.as_ref(),
            include_call_id_in_error_body: settings.include_call_id_in_error_body,
        };
        let error = if let Self::Query(driver) = self {
            Self::Database(backend(driver))
        } else {
            self
        };
        let outage = error.outage();
        let failure = UnhandledFailure {
            exception_type: "UsageError",
            message: &detail,
            cause: Some(match &outage {
                Some(fault) => fault,
                None => &error,
            }),
        };
        unhandled_error_response(request, &failure)
    }

    fn outage(&self) -> Option<DatabaseFault> {
        let Self::Database(error) = self else {
            return None;
        };
        let (error_type, message) = if is_native_transport_error(error) {
            (ErrorType::Connect, error.to_string())
        } else {
            let (DbError::SqlState { source, .. }
            | DbError::Backend { source }
            | DbError::UniqueViolation { source, .. }) = error
            else {
                return None;
            };
            let text = source.driver.as_db_error()?.message();
            if !text.to_ascii_lowercase().contains(STALE_PLAN_MARKER) {
                return None;
            }
            // Only the marker is needed for the shared classifier. Keep driver details private.
            (ErrorType::RawQuery, STALE_PLAN_MARKER.to_owned())
        };
        Some(DatabaseFault {
            error_type,
            message,
            code: None,
            meta_code: None,
            traceback_modules: Vec::new(),
            cause: None,
        })
    }

    #[track_caller]
    pub(super) fn proxy(&self, state: &Dashboard) -> Response {
        let message = self.to_string();
        let caught = if let Some(status) = self.http_status() {
            CaughtException::Http(HttpFailure {
                status_code: status.as_u16(),
                detail: message,
            })
        } else {
            CaughtException::Failure(FailureFacts {
                message: &message,
                exception_type: "UsageError",
                status_code: None,
                param: None,
                database_error: None,
                location: Location::caller(),
            })
        };
        denial_response(&handle_exception_on_proxy(
            caught,
            None,
            &*state.server.proxy_diagnostics.notices,
            None,
        ))
    }
}

use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::classification::STALE_PLAN_MARKER;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use serde::Serialize;
use thiserror::Error;

use crate::member_request_contracts::MemberContractError;

pub const NO_DATABASE_DETAIL: &str = "No db connected";
pub const NO_ACCESS_DETAIL: &str = "You do not have access to this organization";
pub const NOT_FOUND_DETAIL: &str = "Organization not found";
pub const EMPTY_ORGANIZATIONS_DETAIL: &str =
    "Specify list of organization id's to query. Passed in=[]";

#[derive(Debug, Error)]
pub enum OrganizationReadError {
    #[error("No db connected")]
    DatabaseNotConnected,
    #[error("You do not have access to this organization")]
    AccessDenied,
    #[error("Organization not found")]
    NotFound,
    #[error("Specify list of organization id's to query. Passed in=[]")]
    EmptyOrganizations,
    #[error("the organization rows could not be read: {0}")]
    Storage(#[source] DbError),
    #[error("the stored organization rows are not readable: {0}")]
    Contract(#[source] MemberContractError),
    #[error("the stored organization row is not readable: {0}")]
    Row(#[source] serde_json::Error),
    #[error("the organization access check could not run")]
    AccessUnavailable,
    #[error("the caller could not be read: {0}")]
    Caller(#[source] serde_json::Error),
}

#[derive(Serialize)]
struct DetailError {
    error: &'static str,
}

#[derive(Serialize)]
struct ErrorDetailBody {
    detail: DetailError,
}

#[derive(Serialize)]
struct DetailTextBody {
    detail: &'static str,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

fn detail(status: StatusCode, error: &'static str) -> Response {
    let body = ErrorDetailBody {
        detail: DetailError { error },
    };
    (status, AxumJson(body)).into_response()
}

fn internal() -> Response {
    let body = InternalBody {
        error: InternalMessage {
            message: "Internal server error",
            error_type: "internal_server_error",
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, AxumJson(body)).into_response()
}

// otel_unhandled_exception_handler answers an outage with B1217's no_db_connection envelope
fn service_unavailable() -> Response {
    let unavailable = service_unavailable_error(&Chain::default());
    let body = ErrorResponse {
        error: ErrorObject {
            message: unavailable.message,
            error_type: WireField::Text(unavailable.error_type.to_owned()),
            param: WireField::Text(unavailable.param.to_owned()),
            code: WireField::Text(unavailable.code.to_owned()),
        },
    };
    (StatusCode::SERVICE_UNAVAILABLE, AxumJson(body)).into_response()
}

// B1217's native transport faults, plus the stale prepared plan the unhandled handler also answers 503 for
fn is_database_outage(error: &DbError) -> bool {
    if is_native_transport_error(error) {
        return true;
    }
    let driver = match error {
        DbError::Backend { source }
        | DbError::SqlState { source, .. }
        | DbError::UniqueViolation { source, .. } => &source.driver,
        DbError::NoDbConnected
        | DbError::Pool { .. }
        | DbError::InvalidRecord { .. }
        | DbError::CreateNull => return false,
    };
    driver.as_db_error().is_some_and(|database| {
        database
            .message()
            .to_ascii_lowercase()
            .contains(STALE_PLAN_MARKER)
    })
}

impl IntoResponse for OrganizationReadError {
    fn into_response(self) -> Response {
        match self {
            Self::DatabaseNotConnected => {
                detail(StatusCode::INTERNAL_SERVER_ERROR, NO_DATABASE_DETAIL)
            }
            Self::AccessDenied => {
                let body = DetailTextBody {
                    detail: NO_ACCESS_DETAIL,
                };
                (StatusCode::FORBIDDEN, AxumJson(body)).into_response()
            }
            Self::NotFound => detail(StatusCode::NOT_FOUND, NOT_FOUND_DETAIL),
            Self::EmptyOrganizations => detail(StatusCode::BAD_REQUEST, EMPTY_ORGANIZATIONS_DETAIL),
            Self::Storage(source) => {
                if is_database_outage(&source) {
                    tracing::warn!(error = %source, "the organization read database is unavailable");
                    return service_unavailable();
                }
                tracing::error!(error = %source, "the organization read failed");
                internal()
            }
            error @ (Self::Contract(_)
            | Self::Row(_)
            | Self::AccessUnavailable
            | Self::Caller(_)) => {
                tracing::error!(error = %error, "the organization read failed");
                internal()
            }
        }
    }
}

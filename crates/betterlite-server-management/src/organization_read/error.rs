use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::postgres_store::errors::DbError;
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

fn internal() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        AxumJson(InternalBody {
            error: InternalMessage {
                message: "Internal server error",
                error_type: "internal_server_error",
            },
        }),
    )
        .into_response()
}

impl IntoResponse for OrganizationReadError {
    fn into_response(self) -> Response {
        match self {
            Self::DatabaseNotConnected => (
                StatusCode::INTERNAL_SERVER_ERROR,
                AxumJson(ErrorDetailBody {
                    detail: DetailError {
                        error: NO_DATABASE_DETAIL,
                    },
                }),
            )
                .into_response(),
            Self::AccessDenied => (
                StatusCode::FORBIDDEN,
                AxumJson(DetailTextBody {
                    detail: NO_ACCESS_DETAIL,
                }),
            )
                .into_response(),
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                AxumJson(ErrorDetailBody {
                    detail: DetailError {
                        error: NOT_FOUND_DETAIL,
                    },
                }),
            )
                .into_response(),
            Self::EmptyOrganizations => (
                StatusCode::BAD_REQUEST,
                AxumJson(ErrorDetailBody {
                    detail: DetailError {
                        error: EMPTY_ORGANIZATIONS_DETAIL,
                    },
                }),
            )
                .into_response(),
            error @ (Self::Storage(_)
            | Self::Contract(_)
            | Self::Row(_)
            | Self::AccessUnavailable
            | Self::Caller(_)) => {
                tracing::error!(error = %error, "the organization read failed");
                internal()
            }
        }
    }
}

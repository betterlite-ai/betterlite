use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::duration::error::DurationError;
use serde::Serialize;

use crate::budget_api::store::BudgetStoreError;

pub const DB_NOT_CONNECTED: &str = "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys";
pub const NOT_ALLOWED_ACCESS: &str = "Admin-only endpoint. Not allowed to access this.";
pub const NO_DB_CONNECTED: &str = "No db connected";
pub const BUDGET_ID_REQUIRED: &str = "budget_id is required";
pub const EMPTY_BUDGETS: &str = "Specify list of budget id's to query. Passed in=[]";
const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

// The answer LiteLLM gives each failure: an HTTPException detail envelope, or the server's generic 500 body.
#[derive(Debug, thiserror::Error)]
pub enum BudgetApiError {
    #[error("the budget database is not connected")]
    DbNotConnected { status: StatusCode },
    #[error("no database is connected")]
    NoDbConnected,
    #[error("{detail}")]
    BadRequest { detail: String },
    #[error("budget {budget_id} already exists")]
    Duplicate { budget_id: String },
    #[error("the matched budget row is missing")]
    MissingRow,
    #[error("the caller identity could not be read")]
    Caller(#[source] serde_json::Error),
    #[error(transparent)]
    Store(#[from] BudgetStoreError),
    #[error(transparent)]
    Reset(#[from] DurationError),
}

#[derive(Serialize)]
struct DetailBody {
    detail: Detail,
}

#[derive(Serialize)]
struct Detail {
    error: String,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalError,
}

#[derive(Serialize)]
struct InternalError {
    message: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
}

fn detail_response(status: StatusCode, detail: String) -> Response {
    (
        status,
        Json(DetailBody {
            detail: Detail { error: detail },
        }),
    )
        .into_response()
}

fn internal_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody {
            error: InternalError {
                message: INTERNAL_MESSAGE,
                kind: INTERNAL_TYPE,
            },
        }),
    )
        .into_response()
}

impl IntoResponse for BudgetApiError {
    fn into_response(self) -> Response {
        match self {
            Self::DbNotConnected { status } => {
                detail_response(status, String::from(DB_NOT_CONNECTED))
            }
            Self::NoDbConnected => detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                String::from(NO_DB_CONNECTED),
            ),
            Self::BadRequest { detail } => detail_response(StatusCode::BAD_REQUEST, detail),
            Self::Duplicate { budget_id } => detail_response(
                StatusCode::BAD_REQUEST,
                format!("Budget with id '{budget_id}' already exists."),
            ),
            Self::MissingRow | Self::Caller(_) | Self::Store(_) | Self::Reset(_) => {
                internal_response()
            }
        }
    }
}

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_management::user_activity::query::{QueryIssue, QueryIssues};
use serde::Serialize;
use thiserror::Error;

use crate::tool_policy_routes::error::DetailBody;

const SPEND_FORBIDDEN_DETAIL: &str =
    "Only proxy admin roles can view tool spend across the deployment";

#[derive(Debug, Error)]
pub enum ToolReportError {
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    NoDatabase,
    #[error("{SPEND_FORBIDDEN_DETAIL}")]
    SpendForbidden,
    #[error("Tool '{tool_name}' not found")]
    ToolNotFound { tool_name: String },
    #[error("Invalid date format: {value}. Expected: 'YYYY-MM-DD'")]
    InvalidDate { value: String },
    #[error("the query parameters are invalid")]
    Validation { issues: QueryIssues },
    #[error("the database handle could not be used")]
    Database {
        #[from]
        source: DbError,
    },
    #[error("the tool report query failed")]
    Query {
        #[from]
        source: tokio_postgres::Error,
    },
    #[error("{detail}")]
    Failed { detail: String },
}

#[derive(Serialize)]
pub(crate) struct ValidationBody {
    pub(crate) detail: Vec<QueryIssue>,
}

impl IntoResponse for ToolReportError {
    fn into_response(self) -> Response {
        match self {
            Self::NoDatabase => internal(String::from(
                CommonProxyErrors::DbNotConnectedError.as_str(),
            )),
            Self::SpendForbidden => (
                StatusCode::FORBIDDEN,
                Json(DetailBody {
                    detail: String::from(SPEND_FORBIDDEN_DETAIL),
                }),
            )
                .into_response(),
            Self::ToolNotFound { tool_name } => (
                StatusCode::NOT_FOUND,
                Json(DetailBody {
                    detail: format!("Tool '{tool_name}' not found"),
                }),
            )
                .into_response(),
            Self::InvalidDate { value } => (
                StatusCode::BAD_REQUEST,
                Json(DetailBody {
                    detail: format!("Invalid date format: {value}. Expected: 'YYYY-MM-DD'"),
                }),
            )
                .into_response(),
            Self::Validation { issues } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ValidationBody { detail: issues.0 }),
            )
                .into_response(),
            Self::Database { source } => internal(source.to_string()),
            Self::Query { source } => internal(source.to_string()),
            Self::Failed { detail } => internal(detail),
        }
    }
}

fn internal(detail: String) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(DetailBody { detail }),
    )
        .into_response()
}

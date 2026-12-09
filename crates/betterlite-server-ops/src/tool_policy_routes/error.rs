use std::convert::Infallible;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::key_repository::TokenRepositoryError;
use betterlite_db::key_repository::table::TokenTableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::tool_policy_store::errors::ToolPolicyStoreError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::json_body::BodyError;
use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ToolPolicyError {
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    NoDatabase,
    #[error("{detail}")]
    BadRequest { detail: String },
    #[error("{detail}")]
    NotFound { detail: String },
    #[error("{detail}")]
    Failed { detail: String },
    // Store failures carry their typed source; the 500 body renders it at response time.
    #[error("the database handle could not be used")]
    Database {
        #[from]
        source: DbError,
    },
    #[error("the verification token lookup failed")]
    TokenLookup {
        #[from]
        source: TokenRepositoryError<Infallible>,
    },
    #[error("the verification token row could not be read")]
    TokenRow {
        #[from]
        source: TokenTableError,
    },
    #[error("the team lookup failed")]
    TeamLookup {
        #[from]
        source: TeamQueryError,
    },
    #[error("the object permission write failed")]
    PermissionWrite {
        #[from]
        source: TableError,
    },
    #[error("the permission attach failed")]
    Attach {
        #[from]
        source: tokio_postgres::Error,
    },
    #[error("the tool policy registry refresh failed")]
    Refresh {
        #[from]
        source: ToolPolicyStoreError,
    },
}

impl ToolPolicyError {
    #[must_use]
    pub fn scope_exclusive() -> Self {
        Self::BadRequest {
            detail: String::from("Provide either team_id or key_hash, not both"),
        }
    }

    #[must_use]
    pub fn missing_global_policy() -> Self {
        Self::BadRequest {
            detail: String::from("At least one of input_policy or output_policy must be provided"),
        }
    }

    #[must_use]
    pub fn missing_override_scope() -> Self {
        Self::BadRequest {
            detail: String::from(
                "At least one of team_id or key_hash is required to identify the override",
            ),
        }
    }

    #[must_use]
    pub fn scope_not_found() -> Self {
        Self::NotFound {
            detail: String::from("Key or team not found for the given identifier"),
        }
    }

    #[must_use]
    pub fn override_write_failed(tool_name: &str) -> Self {
        Self::Failed {
            detail: format!("Failed to update policy override for tool '{tool_name}'"),
        }
    }

    #[must_use]
    pub fn policy_write_failed(tool_name: &str) -> Self {
        Self::Failed {
            detail: format!("Failed to update policy for tool '{tool_name}'"),
        }
    }

    #[must_use]
    pub fn override_missing(tool_name: &str) -> Self {
        Self::NotFound {
            detail: format!("No override found for tool '{tool_name}' with the given scope"),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct DetailBody {
    pub(crate) detail: String,
}

impl IntoResponse for ToolPolicyError {
    fn into_response(self) -> Response {
        match self {
            Self::Body(error) => error.into_response(),
            Self::NoDatabase => internal(String::from(
                CommonProxyErrors::DbNotConnectedError.as_str(),
            )),
            Self::BadRequest { detail } => {
                (StatusCode::BAD_REQUEST, Json(DetailBody { detail })).into_response()
            }
            Self::NotFound { detail } => {
                (StatusCode::NOT_FOUND, Json(DetailBody { detail })).into_response()
            }
            Self::Failed { detail } => internal(detail),
            Self::Database { source } => internal(source.to_string()),
            Self::TokenLookup { source } => internal(source.to_string()),
            Self::TokenRow { source } => internal(source.to_string()),
            Self::TeamLookup { source } => internal(source.to_string()),
            Self::PermissionWrite { source } => internal(source.to_string()),
            Self::Attach { source } => internal(source.to_string()),
            Self::Refresh { source } => internal(source.to_string()),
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

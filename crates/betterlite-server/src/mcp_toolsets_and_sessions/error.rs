use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_config::sections::mcp_toolset_storage::MCPToolsetStorageError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_mcp::auth::object_permission_hydration::record::AuthDecodeError;
use serde::Serialize;
use thiserror::Error;
use tokio_postgres::error::SqlState;

use crate::mcp::server_admin::error::Issue;
use crate::proxy_helpers::checks::ProxyCheckError;
use crate::search_tool_routes::body::BodyError;

const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

// LiteLLM's _TRANSIENT_DB_UNAVAILABLE_MESSAGE for a database the proxy could not reach
pub(crate) const UNAVAILABLE_MESSAGE: &str = "Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.";
const UNAVAILABLE_TYPE: &str = "no_db_connection";

pub(crate) const CREATE_FORBIDDEN: &str = "Only proxy admins can create MCP toolsets.";
pub(crate) const UPDATE_FORBIDDEN: &str = "Only proxy admins can update MCP toolsets.";
pub(crate) const DELETE_FORBIDDEN: &str = "Only proxy admins can delete MCP toolsets.";
pub(crate) const DETAIL_FORBIDDEN: &str = "API key does not have access to this toolset.";
pub(crate) const VIEW_FORBIDDEN: &str = "Admin access required to view MCP gateway sessions.";
pub(crate) const TERMINATE_FORBIDDEN: &str =
    "Proxy admin access required to terminate MCP gateway sessions.";
pub(crate) const NO_SELECTORS: &str =
    "Provide session_id_prefix and/or user_id to select the sessions to terminate.";

// Every failure the two routers answer with, one variant per cause
#[derive(Debug, Error)]
pub(crate) enum RouteError {
    #[error(transparent)]
    Database(#[from] ProxyCheckError),
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error("the query parameters failed FastAPI request validation")]
    InvalidQuery { issues: Vec<Issue> },
    #[error("{}", CREATE_FORBIDDEN)]
    CreateForbidden,
    #[error("{}", UPDATE_FORBIDDEN)]
    UpdateForbidden,
    #[error("{}", DELETE_FORBIDDEN)]
    DeleteForbidden,
    #[error("{}", DETAIL_FORBIDDEN)]
    DetailForbidden,
    #[error("{}", VIEW_FORBIDDEN)]
    ViewForbidden,
    #[error("{}", TERMINATE_FORBIDDEN)]
    TerminateForbidden,
    #[error("{}", NO_SELECTORS)]
    NoSelectors,
    #[error("{message}")]
    Duplicate { message: String },
    #[error("Toolset '{toolset_id}' not found.")]
    NotFound { toolset_id: String },
    #[error("the toolset store failed")]
    Store(#[source] MCPToolsetStorageError),
    #[error("the caller identity could not be decoded")]
    Caller(#[source] serde_json::Error),
    #[error("the caller's object permission could not be decoded")]
    ObjectPermission(#[source] AuthDecodeError),
    #[error("the management default auth could not be built")]
    DefaultAuth(#[source] AuthError),
}

// The status, response shape and failure-span type each failure takes, decided once
#[derive(Clone, Copy)]
enum FailureClass {
    Validation,
    Http(StatusCode),
    Unavailable,
    Internal,
}

impl FailureClass {
    // LiteLLM's exception type for a failure span, and the status the span reports
    const fn exception(self) -> (&'static str, Option<StatusCode>) {
        match self {
            Self::Validation => (
                "RequestValidationError",
                Some(StatusCode::UNPROCESSABLE_ENTITY),
            ),
            Self::Http(status) => ("HTTPException", Some(status)),
            Self::Unavailable => ("Exception", Some(StatusCode::SERVICE_UNAVAILABLE)),
            Self::Internal => ("Exception", None),
        }
    }
}

// The details the two routers answer with: the {"error": string} object, FastAPI's issue list, or the generic 500
enum Detail {
    Error(ErrorDetail),
    Issues(Vec<Issue>),
    Validation(BodyError),
    Unavailable,
    Generic,
}

// HTTPException(detail=...) and ProxyException both answer with one {"error": string} object
#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

#[derive(Serialize)]
struct DetailBody {
    detail: ErrorDetail,
}

#[derive(Serialize)]
struct IssuesBody {
    detail: Vec<Issue>,
}

#[derive(Serialize)]
struct UnavailableBody {
    error: UnavailableMessage,
}

// ProxyException.to_dict for the service_unavailable_proxy_exception: type no_db_connection, param "None", code "503"
#[derive(Serialize)]
struct UnavailableMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
    param: &'static str,
    code: &'static str,
}

const UNAVAILABLE_PROXY_EXCEPTION: UnavailableMessage = UnavailableMessage {
    message: UNAVAILABLE_MESSAGE,
    error_type: UNAVAILABLE_TYPE,
    param: "None",
    code: "503",
};

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

// LiteLLM's is_database_service_unavailable_error: no pooled connection, a driver transport failure, or a canceled statement (57014)
fn database_unavailable(error: &MCPToolsetStorageError) -> bool {
    let MCPToolsetStorageError::Table(table) = error else {
        return false;
    };
    let TableError::Database(database) = table else {
        return false;
    };
    match database {
        DbError::Pool { .. } | DbError::Backend { .. } => true,
        DbError::SqlState { code, .. } => code == &SqlState::QUERY_CANCELED,
        DbError::NoDbConnected
        | DbError::InvalidRecord { .. }
        | DbError::CreateNull
        | DbError::UniqueViolation { .. } => false,
    }
}

impl RouteError {
    fn class(&self) -> FailureClass {
        if let Self::Store(error) = self {
            return if database_unavailable(error) {
                FailureClass::Unavailable
            } else {
                FailureClass::Internal
            };
        }
        match self {
            Self::Body(_) | Self::InvalidQuery { .. } => FailureClass::Validation,
            Self::Database(error) => FailureClass::Http(error.status_code()),
            Self::CreateForbidden
            | Self::UpdateForbidden
            | Self::DeleteForbidden
            | Self::DetailForbidden
            | Self::ViewForbidden
            | Self::TerminateForbidden => FailureClass::Http(StatusCode::FORBIDDEN),
            Self::NoSelectors => FailureClass::Http(StatusCode::BAD_REQUEST),
            Self::Duplicate { .. } => FailureClass::Http(StatusCode::CONFLICT),
            Self::NotFound { .. } => FailureClass::Http(StatusCode::NOT_FOUND),
            Self::Store(_) | Self::Caller(_) | Self::ObjectPermission(_) | Self::DefaultAuth(_) => {
                FailureClass::Internal
            }
        }
    }

    pub(crate) fn status(&self) -> StatusCode {
        match self.class() {
            FailureClass::Validation => StatusCode::UNPROCESSABLE_ENTITY,
            FailureClass::Http(status) => status,
            FailureClass::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            FailureClass::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn detail(self) -> Detail {
        match self {
            Self::Body(error) => Detail::Validation(error),
            Self::InvalidQuery { issues } => Detail::Issues(issues),
            Self::Database(error) => Detail::Error(ErrorDetail {
                error: error.to_string(),
            }),
            Self::Store(error) if database_unavailable(&error) => Detail::Unavailable,
            Self::Store(_) | Self::Caller(_) | Self::ObjectPermission(_) | Self::DefaultAuth(_) => {
                Detail::Generic
            }
            other @ (Self::CreateForbidden
            | Self::UpdateForbidden
            | Self::DeleteForbidden
            | Self::DetailForbidden
            | Self::ViewForbidden
            | Self::TerminateForbidden
            | Self::NoSelectors
            | Self::Duplicate { .. }
            | Self::NotFound { .. }) => Detail::Error(ErrorDetail {
                error: other.to_string(),
            }),
        }
    }

    // What a failure span receives in LiteLLM's place: the class, the status and a message
    pub(crate) fn facts(&self) -> ExceptionFacts {
        let (class_name, status) = self.class().exception();
        let message = self.to_string();
        exception_facts(class_name, message, status)
    }
}

// Every field named: the fact payload a failure span receives, with the status as its only extra
fn exception_facts(
    class_name: &str,
    message: String,
    status: Option<StatusCode>,
) -> ExceptionFacts {
    let status_code = status.as_ref().map(StatusCode::as_u16);
    ExceptionFacts {
        class_name: class_name.to_owned(),
        class: None,
        message: Some(message),
        code: None,
        status_code,
        response_status_code: status_code,
        llm_provider: None,
        category: None,
        rate_limit_type: None,
        budget_entity_type: None,
        budget_entity_id: None,
        budget_limit: None,
        budget_spend: None,
        proxy_type: None,
        headers: None,
        response_headers: None,
        litellm_response_headers: None,
        traceback_lines: Vec::new(),
    }
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        let status = self.status();
        match self.class() {
            FailureClass::Internal => {
                tracing::error!(error = %self, "the MCP toolset or session request failed");
            }
            FailureClass::Unavailable => {
                tracing::warn!(error = %self, "the database is unavailable");
            }
            FailureClass::Validation | FailureClass::Http(_) => {}
        }
        match self.detail() {
            Detail::Error(detail) => (status, Json(DetailBody { detail })).into_response(),
            Detail::Issues(issues) => (status, Json(IssuesBody { detail: issues })).into_response(),
            Detail::Validation(error) => error.into_response(),
            Detail::Unavailable => (
                status,
                Json(UnavailableBody {
                    error: UNAVAILABLE_PROXY_EXCEPTION,
                }),
            )
                .into_response(),
            Detail::Generic => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(InternalBody {
                    error: InternalMessage {
                        message: INTERNAL_MESSAGE,
                        error_type: INTERNAL_TYPE,
                    },
                }),
            )
                .into_response(),
        }
    }
}

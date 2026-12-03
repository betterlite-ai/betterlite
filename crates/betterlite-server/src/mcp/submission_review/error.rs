use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::classification::STALE_PLAN_MARKER;
use betterlite_db::database_availability::projection::{
    ServiceUnavailable, service_unavailable_error,
};
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_payload::{PayloadError, RequestError};
use betterlite_models::decisions::Json as JsonValue;
use serde::Serialize;

use crate::error_handlers::request::failure_facts;
use crate::mcp::server_admin::error::{Issue, error_object};
use crate::search_tool_routes::body::BodyError;

use super::{CatalogFetchError, ReviewError};

pub(super) const SUBMISSIONS_FORBIDDEN: &str =
    "Admin access required to view MCP server submissions.";
pub(super) const PIN_FORBIDDEN: &str = "Admin access required to pin MCP server tools.";
pub(super) const UNPIN_FORBIDDEN: &str = "Admin access required to unpin MCP server tools.";
pub(super) const APPROVE_FORBIDDEN: &str =
    "Admin access required to approve MCP server submissions.";
pub(super) const REJECT_FORBIDDEN: &str = "Admin access required to reject MCP server submissions.";
pub(super) const REGISTER_ADMIN_FORBIDDEN: &str = "PROXY_ADMIN users should use POST /v1/mcp/server to create servers directly instead of the submission workflow.";
pub(super) const TEAM_REQUIRED: &str =
    "Registration requires an API key associated with a team. Use a team-scoped key.";
pub(super) const STDIO_FORBIDDEN: &str = "stdio MCP servers cannot be submitted via the user registration workflow. Ask a proxy admin to add this server via POST /v1/mcp/server or to declare it in config.yaml.";
pub(super) const ALREADY_ACTIVE: &str = "MCP server is already active.";
pub(super) const ALREADY_REJECTED: &str = "MCP server is already rejected.";

const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

impl From<RequestError> for ReviewError {
    fn from(source: RequestError) -> Self {
        Self::InvalidBody { source }
    }
}

const fn payload_status(error: &PayloadError) -> StatusCode {
    match error {
        PayloadError::UnknownRequiredFields { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        PayloadError::SeparatorInName { .. }
        | PayloadError::DisplayName { .. }
        | PayloadError::ToolPrefix { .. }
        | PayloadError::UpstreamTokenHeader { .. }
        | PayloadError::IdentifierConflict { .. }
        | PayloadError::MissingRequiredFields { .. } => StatusCode::BAD_REQUEST,
    }
}

// The status, response shape and failure-span type each failure takes, decided once
#[derive(Clone, Copy)]
enum FailureClass {
    Validation,
    Database(StatusCode),
    Object(StatusCode),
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
            Self::Database(status) | Self::Object(status) => ("HTTPException", Some(status)),
            Self::Internal => ("Exception", None),
        }
    }
}

impl ReviewError {
    const fn class(&self) -> FailureClass {
        match self {
            Self::Body(_) | Self::InvalidBody { .. } => FailureClass::Validation,
            Self::Database(error) => FailureClass::Database(error.status_code()),
            Self::Payload(error) => FailureClass::Object(payload_status(error)),
            Self::SubmissionsForbidden
            | Self::PinForbidden
            | Self::UnpinForbidden
            | Self::ApproveForbidden
            | Self::RejectForbidden
            | Self::RegisterAdminForbidden => FailureClass::Object(StatusCode::FORBIDDEN),
            Self::TeamRequired
            | Self::StdioForbidden
            | Self::AlreadyActive
            | Self::AlreadyRejected
            | Self::EmptyCatalog { .. }
            | Self::IdentifierConflict { .. } => FailureClass::Object(StatusCode::BAD_REQUEST),
            Self::NotFoundInDatabase { .. } | Self::NotFound { .. } => {
                FailureClass::Object(StatusCode::NOT_FOUND)
            }
            Self::RegisterFailed { .. } => FailureClass::Object(StatusCode::INTERNAL_SERVER_ERROR),
            Self::Catalog(CatalogFetchError::Exception { status, .. }) => {
                FailureClass::Object(*status)
            }
            Self::Store(_)
            | Self::Registry(_)
            | Self::Redaction(_)
            | Self::Catalog(CatalogFetchError::Failed { .. })
            | Self::DefaultAuth(_) => FailureClass::Internal,
        }
    }

    const fn status(&self) -> StatusCode {
        match self.class() {
            FailureClass::Validation => StatusCode::UNPROCESSABLE_ENTITY,
            FailureClass::Database(status) | FailureClass::Object(status) => status,
            FailureClass::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn detail(self) -> ReviewDetail {
        match self {
            Self::Body(error) => ReviewDetail::Validation(error),
            Self::InvalidBody { source } => ReviewDetail::Issues(validation_issues(&source)),
            Self::Database(error) => {
                let fields = error
                    .detail()
                    .unwrap_or_else(|| error_object(error.to_string()));
                ReviewDetail::Object(fields)
            }
            Self::Catalog(CatalogFetchError::Exception { message, .. }) => {
                ReviewDetail::Object(error_object(message))
            }
            Self::Store(_)
            | Self::Registry(_)
            | Self::Redaction(_)
            | Self::Catalog(CatalogFetchError::Failed { .. })
            | Self::DefaultAuth(_) => ReviewDetail::Generic,
            other @ (Self::Payload(_)
            | Self::SubmissionsForbidden
            | Self::PinForbidden
            | Self::UnpinForbidden
            | Self::ApproveForbidden
            | Self::RejectForbidden
            | Self::RegisterAdminForbidden
            | Self::TeamRequired
            | Self::StdioForbidden
            | Self::NotFoundInDatabase { .. }
            | Self::NotFound { .. }
            | Self::AlreadyActive
            | Self::AlreadyRejected
            | Self::EmptyCatalog { .. }
            | Self::IdentifierConflict { .. }
            | Self::RegisterFailed { .. }) => ReviewDetail::Object(error_object(other.to_string())),
        }
    }

    // What a failure span receives in LiteLLM's place: the class, the status and a message with no value in it
    pub(super) fn facts(&self) -> ExceptionFacts {
        let (class_name, status) = self.class().exception();
        failure_facts(
            class_name,
            self.to_string(),
            status.as_ref().map(StatusCode::as_u16),
        )
    }

    // otel_unhandled_exception_handler answers an outage in the cause chain with B1217's 503, not this module's 500
    fn database_outage(&self) -> Option<ServiceUnavailable> {
        let store = match self {
            Self::Store(source) => source,
            Self::Registry(MutationError::Rows(source)) => source.as_ref(),
            Self::Database(_)
            | Self::Body(_)
            | Self::InvalidBody { .. }
            | Self::Payload(_)
            | Self::Registry(MutationError::Build(_) | MutationError::Register(_))
            | Self::Redaction(_)
            | Self::Catalog(_)
            | Self::SubmissionsForbidden
            | Self::PinForbidden
            | Self::UnpinForbidden
            | Self::ApproveForbidden
            | Self::RejectForbidden
            | Self::RegisterAdminForbidden
            | Self::TeamRequired
            | Self::StdioForbidden
            | Self::NotFoundInDatabase { .. }
            | Self::NotFound { .. }
            | Self::AlreadyActive
            | Self::AlreadyRejected
            | Self::EmptyCatalog { .. }
            | Self::IdentifierConflict { .. }
            | Self::RegisterFailed { .. }
            | Self::DefaultAuth(_) => return None,
        };
        if !is_database_outage(native_fault(store)?) {
            return None;
        }
        Some(service_unavailable_error(&Chain::default()))
    }
}

// FastAPI's single body issue, built from the typed parse error only when the response is formatted
fn validation_issues(error: &RequestError) -> Vec<Issue> {
    let msg = match error {
        RequestError::Value(text) => format!("Value error, {text}"),
        RequestError::Shape(source) => source.to_string(),
    };
    vec![Issue {
        kind: "value_error",
        loc: vec![String::from("body")],
        msg,
    }]
}

// the driver failure inside a store or table error; decode, JSON and table failures are not outages
fn native_fault(error: &McpTableError) -> Option<&DbError> {
    match error {
        McpTableError::Database(source) => Some(source),
        McpTableError::Table(TableError::Database(source)) => Some(source),
        McpTableError::Table(
            TableError::Batch(_)
            | TableError::Row(_)
            | TableError::MissingRow
            | TableError::RowCount { .. }
            | TableError::Publish { .. },
        )
        | McpTableError::Decode(_)
        | McpTableError::Json(_)
        | McpTableError::MissingServerId
        | McpTableError::ServerNotFound { .. } => None,
    }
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

enum ReviewDetail {
    Object(BTreeMap<String, JsonValue>),
    Issues(Vec<Issue>),
    Validation(BodyError),
    Generic,
}

#[derive(Serialize)]
struct DetailBody {
    detail: BTreeMap<String, JsonValue>,
}

#[derive(Serialize)]
struct IssuesBody {
    detail: Vec<Issue>,
}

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

// B1217's projection, whose message is the pinned transient outage text
fn database_unavailable(unavailable: ServiceUnavailable) -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: unavailable.message,
            error_type: WireField::Text(unavailable.error_type.to_owned()),
            param: WireField::Text(unavailable.param.to_owned()),
            code: WireField::Text(unavailable.code.to_owned()),
        },
    };
    (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
}

impl IntoResponse for ReviewError {
    fn into_response(self) -> Response {
        if let Some(unavailable) = self.database_outage() {
            tracing::warn!(error = %self, "the MCP submission review database is unavailable");
            return database_unavailable(unavailable);
        }
        let status = self.status();
        if matches!(self.class(), FailureClass::Internal) {
            tracing::error!(error = %self, "the MCP submission review request failed");
        }
        match self.detail() {
            ReviewDetail::Object(fields) => {
                (status, Json(DetailBody { detail: fields })).into_response()
            }
            ReviewDetail::Issues(issues) => {
                (status, Json(IssuesBody { detail: issues })).into_response()
            }
            ReviewDetail::Validation(error) => error.into_response(),
            ReviewDetail::Generic => (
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

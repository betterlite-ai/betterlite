use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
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
use betterlite_mcp::registry_reload::error::MutationError;

use super::ReviewError;

// otel_unhandled_exception_handler answers an outage in the cause chain with B1217's 503, not this module's 500
pub(super) fn database_outage(error: &ReviewError) -> Option<ServiceUnavailable> {
    let store = match error {
        ReviewError::Store(source) => source,
        ReviewError::Registry(MutationError::Rows(source)) => source.as_ref(),
        ReviewError::Database(_)
        | ReviewError::Body(_)
        | ReviewError::InvalidBody { .. }
        | ReviewError::Payload(_)
        | ReviewError::Registry(MutationError::Build(_) | MutationError::Register(_))
        | ReviewError::Redaction(_)
        | ReviewError::Catalog(_)
        | ReviewError::SubmissionsForbidden
        | ReviewError::PinForbidden
        | ReviewError::UnpinForbidden
        | ReviewError::ApproveForbidden
        | ReviewError::RejectForbidden
        | ReviewError::RegisterAdminForbidden
        | ReviewError::TeamRequired
        | ReviewError::StdioForbidden
        | ReviewError::NotFoundInDatabase { .. }
        | ReviewError::NotFound { .. }
        | ReviewError::AlreadyActive
        | ReviewError::AlreadyRejected
        | ReviewError::EmptyCatalog { .. }
        | ReviewError::IdentifierConflict { .. }
        | ReviewError::RegisterFailed { .. }
        | ReviewError::DefaultAuth(_) => return None,
    };
    if !is_database_outage(native_fault(store)?) {
        return None;
    }
    Some(service_unavailable_error(&Chain::default()))
}

// the driver failure inside a store or table error; decode, JSON and table failures are not outages
const fn native_fault(error: &McpTableError) -> Option<&DbError> {
    match error {
        McpTableError::Database(source) | McpTableError::Table(TableError::Database(source)) => {
            Some(source)
        }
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

// B1217's projection, whose message is the pinned transient outage text
pub(super) fn database_unavailable(unavailable: ServiceUnavailable) -> Response {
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

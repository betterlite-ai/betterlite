use betterlite_config::sections::mcp_toolset_storage::MCPToolsetStorageError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::errors::DbError;

// LiteLLM's is_database_transport_error reads these out of the message, so a timeout is a 503 and a syntax error is not
const OUTAGE_KEYWORDS: [&str; 13] = [
    "can't reach database server",
    "cannot reach database server",
    "can't connect",
    "cannot connect",
    "connection error",
    "connection closed",
    "timed out",
    "timeout",
    "connection refused",
    "network is unreachable",
    "no route to host",
    "broken pipe",
    "cached plan must not change result type",
];

// LiteLLM's is_database_service_unavailable_error: no pooled connection, a driver transport failure, or a SQLSTATE whose message names an outage
pub(super) fn database_unavailable(error: &MCPToolsetStorageError) -> bool {
    let MCPToolsetStorageError::Table(TableError::Database(database)) = error else {
        return false;
    };
    match database {
        DbError::Pool { .. } | DbError::Backend { .. } => true,
        DbError::SqlState { source, .. } => message_marks_an_outage(source),
        DbError::NoDbConnected
        | DbError::InvalidRecord { .. }
        | DbError::CreateNull
        | DbError::UniqueViolation { .. } => false,
    }
}

// The server message the store kept as its driver error, read through LiteLLM's outage keyword list
fn message_marks_an_outage(source: &DriverError) -> bool {
    source.driver.as_db_error().is_some_and(|error| {
        let message = error.message().to_ascii_lowercase();
        OUTAGE_KEYWORDS
            .iter()
            .any(|keyword| message.contains(keyword))
    })
}

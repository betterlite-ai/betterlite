use std::convert::Infallible;
use std::error::Error as StdError;
use std::io;

use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_db::table_ops::rows::RowError;

#[must_use]
pub(crate) fn into_db_error(error: TableOpsError<Infallible>) -> DbError<RowError> {
    match error {
        TableOpsError::NoDbConnected => DbError::NoDbConnected,
        TableOpsError::Database { source } => source,
        TableOpsError::Lookup { source } => match source {},
        table_error @ (TableOpsError::MissingAttribute { .. }
        | TableOpsError::MissingField { .. }
        | TableOpsError::WrongType { .. }
        | TableOpsError::Encode { .. }
        | TableOpsError::Timeout { .. }) => DbError::InvalidRecord {
            source: RowError::Json(serde_json::Error::io(io::Error::other(
                PreservedTableError {
                    source: table_error,
                },
            ))),
        },
    }
}

#[must_use]
pub(super) fn preserved_table_error(
    error: &DbError<RowError>,
) -> Option<&TableOpsError<Infallible>> {
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(cause) = current {
        if let Some(table) = cause.downcast_ref::<TableOpsError<Infallible>>() {
            return Some(table);
        }
        current = cause.source();
    }
    None
}

// The legacy ConfigRowReader error only carries RowError; keep the table error reachable as the typed source.
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
struct PreservedTableError {
    #[source]
    source: TableOpsError<Infallible>,
}

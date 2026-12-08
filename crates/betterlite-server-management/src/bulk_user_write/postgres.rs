use std::convert::Infallible;
use std::fmt::Display;

use betterlite_db::database_faults::ErrorType;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::team_repository::repository::TeamQueryError;

use super::error::BulkWriteError;

mod roster;
mod user_table;

pub use roster::PostgresTeamRoster;
pub use user_table::PostgresUserTable;

// B872 reads a transport fault as an outcome that may have landed; a rejected statement never did
fn fault_type<E>(error: &DbError<E>) -> ErrorType {
    if is_native_transport_error(error) {
        return ErrorType::Read;
    }
    match error {
        DbError::UniqueViolation { .. } => ErrorType::UniqueViolation,
        DbError::SqlState { .. } | DbError::InvalidRecord { .. } => ErrorType::Data,
        DbError::Backend { .. } | DbError::CreateNull => ErrorType::Other,
        DbError::NoDbConnected | DbError::Pool { .. } => ErrorType::Connect,
    }
}

fn fault_error<E: Display>(error: &DbError<E>) -> BulkWriteError {
    BulkWriteError::Database {
        message: error.to_string(),
        error_type: fault_type(error),
    }
}

fn driver_error(source: tokio_postgres::Error) -> BulkWriteError {
    fault_error(&backend::<Infallible>(source))
}

fn team_error(error: TeamQueryError) -> BulkWriteError {
    match error {
        TeamQueryError::Database { source } => fault_error(&source),
        TeamQueryError::Record { source } => BulkWriteError::Store {
            message: source.to_string(),
        },
    }
}

use std::convert::Infallible;

use betterlite_db::database_faults::ErrorType;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;

use super::error::BulkWriteError;

pub mod roster;
pub mod user_table;

// B872 reads a transport fault as an outcome that may have landed; a rejected statement never did
fn fault_type(error: &DbError<Infallible>) -> ErrorType {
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

impl From<DbError<Infallible>> for BulkWriteError {
    fn from(source: DbError<Infallible>) -> Self {
        let error_type = fault_type(&source);
        BulkWriteError::Database { source, error_type }
    }
}

impl From<TeamQueryError> for BulkWriteError {
    fn from(error: TeamQueryError) -> Self {
        match error {
            TeamQueryError::Database { source } => BulkWriteError::from(source),
            TeamQueryError::Record { source } => BulkWriteError::Store { source },
        }
    }
}

use crate::key_update_write::error::UpdateError;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use std::num::TryFromIntError;
use tokio::time::error::Elapsed;

#[derive(Debug, thiserror::Error)]
pub enum BulkError {
    #[error("{message}")]
    Http { status: u16, message: &'static str },
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error(transparent)]
    Row(#[from] TokenDecodeError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Update(Box<UpdateError>),
    #[error(transparent)]
    Guard(#[from] ManagementGuardError),
    #[error("key query timed out")]
    Timeout(#[from] Elapsed),
    #[error("batch count cannot be represented")]
    Count(#[from] TryFromIntError),
}

impl From<UpdateError> for BulkError {
    fn from(source: UpdateError) -> Self {
        Self::Update(Box::new(source))
    }
}

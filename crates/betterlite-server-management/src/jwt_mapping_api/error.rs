use axum::http::StatusCode;
use betterlite_db::postgres_store::errors::DbError;
use thiserror::Error;

// The route-owned HTTPException: FastAPI's {"detail": ...} under the status the endpoint chose.
#[derive(Debug, Error)]
#[error("{detail}")]
pub struct JwtMappingFailure {
    pub status: StatusCode,
    pub detail: String,
}

#[derive(Debug, Error)]
pub enum JwtMappingStoreError {
    #[error("the JWT key mapping query failed")]
    Database(#[source] Box<DbError>),
    #[error("the JWT key mapping write conflicts with an existing row")]
    Unique(#[source] Box<DbError>),
    #[error("the JWT key mapping write references an unknown virtual key")]
    ForeignKey(#[source] Box<DbError>),
    #[error("the selected JWT key mapping row did not decode")]
    Row(#[source] tokio_postgres::Error),
}

impl From<DbError> for JwtMappingStoreError {
    fn from(error: DbError) -> Self {
        Self::Database(Box::new(error))
    }
}

#[derive(Debug, Error)]
#[error("the auth cache refused the JWT key mapping eviction")]
pub struct JwtMappingCacheError;

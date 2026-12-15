use betterlite_db::postgres_store::errors::DbError;
use std::num::{ParseIntError, TryFromIntError};

#[derive(Debug, thiserror::Error)]
pub enum AttachmentImpactError {
    #[error("invalid MAX_POLICY_ESTIMATE_IMPACT_ROWS: {0}")]
    Limit(#[from] ParseIntError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("impact count exceeds the response range")]
    Count(#[from] TryFromIntError),
}

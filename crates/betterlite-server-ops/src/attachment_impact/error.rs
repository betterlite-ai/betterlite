use betterlite_db::postgres_store::errors::DbError;
use betterlite_env::EnvError;
use std::num::TryFromIntError;

#[derive(Debug, thiserror::Error)]
pub enum AttachmentImpactError {
    #[error(transparent)]
    Limit(#[from] EnvError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("impact count exceeds the response range")]
    Count(#[from] TryFromIntError),
}

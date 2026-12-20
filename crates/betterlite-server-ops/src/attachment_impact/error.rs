use betterlite_db::postgres_store::errors::DbError;
use betterlite_env::EnvError;
use std::num::TryFromIntError;
use std::time::Duration;
use tokio::time::error::Elapsed;

#[derive(Debug, thiserror::Error)]
pub enum AttachmentImpactError {
    #[error(transparent)]
    Limit(#[from] EnvError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("the attachment impact {operation} did not finish within {deadline:?}")]
    Timeout {
        operation: &'static str,
        deadline: Duration,
        #[source]
        source: Elapsed,
    },
    #[error("impact count exceeds the response range")]
    Count(#[from] TryFromIntError),
}

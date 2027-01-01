use async_trait::async_trait;
use rust_decimal::Decimal;
use thiserror::Error;

use crate::current_spend::{CurrentSpendError, SpendQuery};
use crate::spend_reseed::cache::dual::ReseedCacheError;

// the cross-pod read the hard and window checks perform; a read that cannot be verified keeps the 503 the reader raises
pub type SpendReadError = CurrentSpendError<SpendReadFailure>;

#[derive(Debug, Error)]
pub enum SpendReadFailure {
    #[error("{0}")]
    Backend(#[source] ReseedCacheError),
    #[error("{0}")]
    Message(String),
}

#[async_trait]
pub trait SpendReader: Send + Sync {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError>;
}

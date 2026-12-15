use betterlite_cache::backend::BackendError;
use thiserror::Error;

// reservations enabled without the counters they settle against would refuse every charge after taking it
#[derive(Debug, Error)]
pub enum BudgetServicesError {
    #[error("budget reservations are enabled but no settlement backend was supplied")]
    MissingSettlementBackend,
    #[error("the spend cache could not be built")]
    Cache(#[source] BackendError),
}

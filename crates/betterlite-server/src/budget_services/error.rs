use betterlite_cache::backend::BackendError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BudgetServicesError {
    #[error("the spend cache could not be built")]
    Cache(#[source] BackendError),
}

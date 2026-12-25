use thiserror::Error;

use crate::adaptive_classification::request_type::RequestType;
use crate::adaptive_selection::error::AdaptiveSelectionError;
use crate::bandit_math::error::BanditMathError;

#[derive(Debug, Error)]
pub enum AdaptivePersistenceError {
    #[error(transparent)]
    Bandit(#[from] BanditMathError),
    #[error(transparent)]
    Selection(#[from] AdaptiveSelectionError),
    // a cold-start cell exists for every available model, so this is config changing under a running service
    #[error("adaptive router {router_name} has no cell for {request_type} model {model}")]
    MissingCell {
        router_name: String,
        request_type: RequestType,
        model: String,
    },
}

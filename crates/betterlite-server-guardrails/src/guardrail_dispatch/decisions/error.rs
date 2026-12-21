use std::error::Error;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum GuardDecisionsError {
    #[error("no decisions client is installed; the server fills it at start")]
    Unfilled,
    #[error("decisions client error: {source}")]
    Upstream {
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

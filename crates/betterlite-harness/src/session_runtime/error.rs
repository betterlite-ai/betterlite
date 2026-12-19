use std::io;

use thiserror::Error;

use crate::errors::HarnessError;
use crate::session::validation::ValidationError;

#[derive(Debug, Error)]
pub enum SessionRuntimeError {
    #[error("{0}")]
    Harness(#[from] HarnessError),
    #[error("{0}")]
    Validation(#[from] ValidationError),
    #[error("a turn is already running on this session")]
    TurnRunning,
    #[error("the session model endpoint failed: {source}")]
    Endpoint {
        #[source]
        source: io::Error,
    },
}

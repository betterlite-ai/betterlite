use thiserror::Error;

use crate::errors::HarnessError;
use crate::session::BuildError;
use crate::session_runtime::error::SessionRuntimeError;

#[derive(Debug, Error)]
pub enum AgentBuildError {
    #[error("{0}")]
    Build(#[from] BuildError),
    #[error("{0}")]
    Session(#[from] SessionRuntimeError),
    #[error("{0}")]
    State(#[source] HarnessError),
    #[error("State has no native session id to resume")]
    NoNativeId,
}

#[derive(Debug, Error)]
pub enum AgentRunError {
    #[error("{0}")]
    Build(#[from] AgentBuildError),
    #[error("{0}")]
    Session(#[from] SessionRuntimeError),
    #[error("turn ended without a result")]
    NoResult,
}

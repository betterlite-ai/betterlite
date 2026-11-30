use std::io;

use thiserror::Error;

use crate::agent_api::error::{AgentBuildError, AgentRunError};
use crate::session_runtime::error::SessionRuntimeError;

#[derive(Debug, Error)]
pub enum SyncBridgeError {
    #[error(
        "litellm.{name}() cannot be called from a running event loop; use `await litellm.a{name}(...)` instead"
    )]
    InRunningLoop { name: &'static str },
    #[error("the harness loop stopped before the call finished")]
    LoopLost,
    #[error("a turn is already running on this session")]
    TurnRunning,
    #[error("the harness loop failed to start: {0}")]
    RuntimeStart(#[source] io::Error),
    #[error("{0}")]
    Session(#[from] SessionRuntimeError),
    #[error("{0}")]
    Build(#[from] AgentBuildError),
    #[error("{0}")]
    Run(#[from] AgentRunError),
}

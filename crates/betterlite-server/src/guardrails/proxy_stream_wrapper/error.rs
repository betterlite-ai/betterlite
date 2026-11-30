use std::fmt;
use std::sync::Arc;

use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::unified_dispatch::emit::StreamHttpError;
use thiserror::Error;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_executor::error::PipelineExecError;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;
use crate::guardrails::unified_stream_hook::settings::InvalidFlag;

// The provider's own failure, before any guardrail touched the stream
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct UpstreamError {
    pub message: String,
}

// Why the stream ended early, in the kinds the deferred logging has to tell apart
#[derive(Debug, Error)]
pub enum StreamWrapFailure {
    #[error(transparent)]
    Upstream(#[from] UpstreamError),
    #[error(transparent)]
    Proxy(#[from] ProxyHookError),
    #[error(transparent)]
    Guardrail(#[from] GuardrailFailure),
    #[error(transparent)]
    InvalidFlag(#[from] InvalidFlag),
    #[error("the post-call gate of the guardrail failed")]
    Gate {
        #[source]
        source: GuardrailSelectionError,
    },
    #[error(transparent)]
    Http(#[from] StreamHttpError),
    #[error(transparent)]
    Pipeline(#[from] PipelineExecError),
}

// The same failure stays one error while the chain moves it through hooks, so the stack can tell it apart
#[derive(Error)]
#[error("{failure}")]
pub struct StreamWrapError {
    #[source]
    pub(crate) failure: StreamWrapFailure,
    pub(crate) identity: Arc<()>,
}

impl StreamWrapError {
    // LiteLLM's isinstance(error, _PROXY_ONLY_LLM_API_ERRORS): HTTPException, ProxyException or GuardrailRaisedException
    #[must_use]
    pub const fn is_proxy_only(&self) -> bool {
        match &self.failure {
            StreamWrapFailure::Proxy(error) => matches!(
                error,
                ProxyHookError::Http { .. }
                    | ProxyHookError::Proxy(_)
                    | ProxyHookError::GuardrailRaised { .. }
            ),
            StreamWrapFailure::Guardrail(error) => matches!(
                error,
                GuardrailFailure::Http { .. }
                    | GuardrailFailure::HttpObject { .. }
                    | GuardrailFailure::GuardrailRaised { .. }
            ),
            StreamWrapFailure::Http(_) => true,
            StreamWrapFailure::Upstream(_)
            | StreamWrapFailure::InvalidFlag(_)
            | StreamWrapFailure::Gate { .. }
            | StreamWrapFailure::Pipeline(_) => false,
        }
    }
}

// a clone carries the same token, so equality is the Python `e is upstream.failure` test
impl PartialEq for StreamWrapError {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
}

impl fmt::Debug for StreamWrapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.failure, formatter)
    }
}

impl From<UpstreamError> for StreamWrapError {
    fn from(source: UpstreamError) -> Self {
        Self {
            failure: StreamWrapFailure::Upstream(source),
            identity: Arc::new(()),
        }
    }
}

impl From<ProxyHookError> for StreamWrapError {
    fn from(source: ProxyHookError) -> Self {
        Self {
            failure: StreamWrapFailure::Proxy(source),
            identity: Arc::new(()),
        }
    }
}

impl From<GuardrailFailure> for StreamWrapError {
    fn from(source: GuardrailFailure) -> Self {
        Self {
            failure: StreamWrapFailure::Guardrail(source),
            identity: Arc::new(()),
        }
    }
}

impl From<InvalidFlag> for StreamWrapError {
    fn from(source: InvalidFlag) -> Self {
        Self {
            failure: StreamWrapFailure::InvalidFlag(source),
            identity: Arc::new(()),
        }
    }
}

impl From<StreamHttpError> for StreamWrapError {
    fn from(source: StreamHttpError) -> Self {
        Self {
            failure: StreamWrapFailure::Http(source),
            identity: Arc::new(()),
        }
    }
}

impl From<PipelineExecError> for StreamWrapError {
    fn from(source: PipelineExecError) -> Self {
        Self {
            failure: StreamWrapFailure::Pipeline(source),
            identity: Arc::new(()),
        }
    }
}

impl From<GuardrailSelectionError> for StreamWrapError {
    fn from(source: GuardrailSelectionError) -> Self {
        Self {
            failure: StreamWrapFailure::Gate { source },
            identity: Arc::new(()),
        }
    }
}

// B6260 reports the inner stream's error as the loop's source; that same error passes on, token and all
impl From<StreamHookError<StreamWrapError>> for StreamWrapError {
    fn from(error: StreamHookError<StreamWrapError>) -> Self {
        match error {
            StreamHookError::InvalidFlag(source) => Self::from(source),
            StreamHookError::Gate { source } => Self::from(source),
            StreamHookError::Loop(StreamLoopError::Guardrail { source }) => Self::from(source),
            StreamHookError::Loop(StreamLoopError::Block { source }) => Self::from(source),
            StreamHookError::Loop(StreamLoopError::Http { source }) => Self::from(source),
            StreamHookError::Loop(StreamLoopError::Source { source }) => source,
        }
    }
}

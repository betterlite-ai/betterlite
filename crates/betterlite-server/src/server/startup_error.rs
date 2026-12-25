use std::io;

use betterlite_error::envelope::EnvelopeError;
use betterlite_logging::logging_service_events::pipeline::PipelineError;
use betterlite_logging::registry::error::RegistryError;
use thiserror::Error;

use super::chat_setup::vertex_embedding::VertexEmbeddingSetupError;
use super::error::ChatCallsError;
use super::logging_start::SuccessInputsError;
use super::parallel_limiter::error::ParallelLimiterError;
use super::shared_state::SharedStateError;
use crate::alerting::bindings::AlertBindingError;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::management::memory_sso::generation::SsoLoadError;
use crate::proxy_logging::translations::error::TranslationsError;
use crate::state::sdk_callbacks::error::SdkCallbackError;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error(transparent)]
    ErrorLayer {
        #[from]
        source: EnvelopeError,
    },
    #[error("failed to register {signal} handler: {source}")]
    SignalRegistration {
        signal: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("failed to bind {address}: {source}")]
    Bind {
        address: String,
        #[source]
        source: io::Error,
    },
    #[error("failed to read the listening address: {source}")]
    ListenerAddress {
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    ChatCalls {
        #[from]
        source: ChatCallsError,
    },
    #[error(transparent)]
    VertexEmbedding(#[from] VertexEmbeddingSetupError),
    #[error(transparent)]
    SharedState(#[from] SharedStateError),
    #[error(transparent)]
    Logging(#[from] PipelineError),
    #[error(transparent)]
    SuccessInputs(#[from] SuccessInputsError),
    #[error(transparent)]
    ParallelLimiter(#[from] ParallelLimiterError),
    #[error(transparent)]
    Translations(#[from] TranslationsError),
    #[error(transparent)]
    AlertBindings(#[from] AlertBindingError),
    // the registry's error already names the callback, so startup reports it as it is
    #[error(transparent)]
    CallbackLoggers(#[from] RegistryError),
    #[error("could not install SDK callbacks: {source}")]
    SdkCallbacks {
        #[from]
        source: SdkCallbackError,
    },
    #[error("could not load the SSO settings: {source}")]
    SsoSettings {
        #[from]
        source: SsoLoadError,
    },
    // boxed: RouterCallsError holds a ConfigError inline, and every startup Result carries this enum
    #[error("the router's calls could not be built: {0}")]
    RouterCalls(#[source] Box<RouterCallsError>),
}

impl From<RouterCallsError> for ServerError {
    fn from(source: RouterCallsError) -> Self {
        Self::RouterCalls(Box::new(source))
    }
}

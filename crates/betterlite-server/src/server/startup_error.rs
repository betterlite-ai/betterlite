use std::io;
use std::sync::Arc;

use betterlite_error::envelope::EnvelopeError;
use betterlite_guardrails::guardrail_startup::error::StartupError;
use betterlite_logging::logging_service_events::pipeline::PipelineError;
use betterlite_logging::registry::error::RegistryError;
use betterlite_router::adaptive_persistence::error::AdaptivePersistenceError;
use betterlite_router::strategy_registration::error::RegistrationError;
use thiserror::Error;

use super::chat_setup::vertex_embedding::VertexEmbeddingSetupError;
use super::error::ChatCallsError;
use super::listener::ListenerError;
use super::logging_start::SuccessInputsError;
use super::parallel_limiter::error::ParallelLimiterError;
use super::shared_state::SharedStateError;
use crate::alerting::bindings::AlertBindingError;
use crate::app::callbacks::hooks::HookError;
use crate::app::callbacks::telemetry::TelemetryError;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::management::memory_sso::generation::SsoLoadError;
use crate::app::mcp::upstream::UpstreamBuildError;
use crate::app::pass_through::routes::deps::DepsError;
use crate::proxy_logging::hooks_service::HooksServiceError;
use crate::proxy_logging::translations::error::TranslationsError;
use crate::state::sdk_callbacks::error::SdkCallbackError;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error(transparent)]
    Telemetry(#[from] Arc<TelemetryError>),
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
    Listener(#[from] ListenerError),
    #[error(transparent)]
    ChatCalls {
        #[from]
        source: Arc<ChatCallsError>,
    },
    #[error("MCP upstream initialization failed: {0}")]
    McpUpstream(#[from] Arc<UpstreamBuildError>),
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
    // a proxy hook name whose builder refused it, or the registry error naming it
    #[error(transparent)]
    Hooks(#[from] HookError),
    #[error(transparent)]
    LegacyGuardrails(#[from] StartupError),
    #[error(transparent)]
    HooksService(#[from] HooksServiceError),
    // LiteLLM builds this interception from a legacy guardrail too, so starting it as a no-op logger would never run it
    #[error(
        "the legacy guardrail callback '{callback}' is an SDK interception that startup builds only from litellm_settings.callbacks"
    )]
    LegacyHookCallback { callback: String },
    #[error("could not install SDK callbacks: {source}")]
    SdkCallbacks {
        #[from]
        source: SdkCallbackError,
    },
    // Router(model_list=...) raises the strategy error at proxy start, so the gateway does not serve without it
    #[error("the configured routing strategies cannot be registered: {0}")]
    StrategyRegistration(#[source] Box<RegistrationError>),
    #[error("the adaptive routers' persisted state cannot be loaded: {0}")]
    AdaptivePersistence(#[source] Box<AdaptivePersistenceError>),
    #[error("could not load the SSO settings: {source}")]
    SsoSettings {
        #[from]
        source: SsoLoadError,
    },
    // boxed: RouterCallsError holds a ConfigError inline, and every startup Result carries this enum
    #[error("the router's calls could not be built: {0}")]
    RouterCalls(#[source] Box<RouterCallsError>),
    // LiteLLM reads MAX_TIME_TO_CLEAR_QUEUE with float() at import, so a bad value stops the proxy before it serves
    #[error("the pass-through logging runtime could not be built: {0}")]
    PassThroughRuntime(#[source] Box<DepsError>),
}

impl From<RouterCallsError> for ServerError {
    fn from(source: RouterCallsError) -> Self {
        Self::RouterCalls(Box::new(source))
    }
}

impl From<DepsError> for ServerError {
    fn from(source: DepsError) -> Self {
        Self::PassThroughRuntime(Box::new(source))
    }
}

use async_trait::async_trait;
use betterlite_core::api::realtime_contracts::config::{BaseRealtimeConfig, Environment};
use betterlite_core::api::realtime_contracts::error::{HeaderMap, WebSocketError};
use betterlite_core::api::realtime_contracts::events::{
    RealtimeResponseTransformInput, RealtimeResponseTypedDict,
};
use betterlite_core::api::realtime_contracts::transport::{RealtimeBackend, RealtimeMessage};

// The direct sessions run without a provider config, the way OpenAIRealtime, XAIRealtime and AzureOpenAIRealtime build their own plan
pub(super) struct NoProvider;

#[derive(Debug, thiserror::Error)]
#[error("the direct realtime session has no provider config")]
pub(super) struct NoProviderError;

impl BaseRealtimeConfig for NoProvider {
    type Error = NoProviderError;
    type Backend = NoProviderBackend;

    fn validate_environment(
        &self,
        _environment: &Environment<'_>,
    ) -> Result<HeaderMap, NoProviderError> {
        Err(NoProviderError)
    }

    // the relay never reaches a transform while provider is None, so reaching one is a wiring bug
    fn transform_realtime_request(
        &self,
        _message: &str,
        _model: &str,
        _session_configuration_request: Option<&str>,
    ) -> Result<Vec<RealtimeMessage>, NoProviderError> {
        Err(NoProviderError)
    }

    fn transform_realtime_response(
        &self,
        _message: &RealtimeMessage,
        _model: &str,
        _input: &RealtimeResponseTransformInput,
    ) -> Result<RealtimeResponseTypedDict, NoProviderError> {
        Err(NoProviderError)
    }
}

// The config's associated backend type, which only satisfies the trait; a direct session dials through B10211
pub(super) struct NoProviderBackend;

#[async_trait]
impl RealtimeBackend for NoProviderBackend {
    async fn send(&mut self, _message: RealtimeMessage) -> Result<(), WebSocketError> {
        Err(WebSocketError {
            message: String::from("the direct realtime session has no provider backend"),
        })
    }

    async fn recv(&mut self, _decode: Option<bool>) -> Result<RealtimeMessage, WebSocketError> {
        Err(WebSocketError {
            message: String::from("the direct realtime session has no provider backend"),
        })
    }

    async fn close(&mut self) -> Result<(), WebSocketError> {
        Err(WebSocketError {
            message: String::from("the direct realtime session has no provider backend"),
        })
    }
}

use std::sync::{Arc, Mutex};

use super::host::GatewayHost;
use super::live_keys::anthropic_send;
use super::stream_logging::NativeStreams;
use super::{GatewayMessagesConfig, GatewaySetupError};
use async_trait::async_trait;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::{
    NativeMessagesCall, NativeMessagesPort, NativeMessagesTarget,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_provider::api::messages_native_prepare::anthropic_send::copilot::CopilotTarget;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;

mod host_call;
mod stream;
mod vertex;

type PortResult<T> = Result<T, Box<NativeMessagesFailure>>;

// logging is the request's own state, which the upstream exchange is recorded on; an advisor sub-call or a router call holds none
pub(crate) struct GatewayNativePort {
    pub(super) host: Result<Arc<GatewayHost>, Arc<GatewaySetupError>>,
    pub(super) logging: Option<Arc<Mutex<LoggingState>>>,
    pub(super) streams: Option<Arc<NativeStreams>>,
}

impl GatewayNativePort {
    fn gateway(&self) -> Result<&Arc<GatewayHost>, MessagesFailure> {
        self.host
            .as_ref()
            .map_err(|error| MessagesFailure::plain(error.to_string()))
    }

    #[cfg_attr(test, mutants::skip)]
    async fn send(
        &self,
        call: NativeMessagesCall<GatewayMessagesConfig>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let config = match &call.target {
            NativeMessagesTarget::Provider(config) => config.clone(),
            NativeMessagesTarget::OpenAiLike { .. } => {
                return Err(not_built("anthropic_messages"));
            }
        };
        match config {
            GatewayMessagesConfig::Unbuilt(entry) => Err(not_built(entry)),
            GatewayMessagesConfig::VertexAi => {
                let host = self.gateway().map_err(MessagesFailure::into_native)?;
                vertex::execute(host, call, self.logging.as_deref())
                    .await
                    .map_err(|failure| *failure)
            }
            GatewayMessagesConfig::Anthropic => {
                let host = self.gateway().map_err(MessagesFailure::into_native)?;
                anthropic_send(host, call, self.logging.as_deref())
                    .await
                    .map_err(|failure| *failure)
            }
            GatewayMessagesConfig::GithubCopilot => {
                let host = self.gateway().map_err(MessagesFailure::into_native)?;
                let target = CopilotTarget {
                    runtime: Arc::clone(&host.subscription),
                };
                host.anthropic
                    .send_to(call, &target, self.logging.as_deref())
                    .await
                    .map_err(MessagesFailure::into_native)
            }
            GatewayMessagesConfig::Host(host_config) => {
                let host = self.gateway().map_err(MessagesFailure::into_native)?;
                host_call::execute(host, &host_config, call, self.logging.as_deref())
                    .await
                    .map_err(|failure| *failure)
            }
        }
    }
}

#[async_trait]
impl NativeMessagesPort<GatewayMessagesConfig> for GatewayNativePort {
    #[cfg_attr(test, mutants::skip)]
    async fn execute(
        &self,
        call: NativeMessagesCall<GatewayMessagesConfig>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let answered = Box::pin(self.send(call)).await?;
        // LiteLLM logs a native stream on the request's own logging object, so a call without one logs nothing
        let (Some(streams), Some(request)) = (&self.streams, &self.logging) else {
            return Ok(answered);
        };
        Ok(streams.logged(answered, request))
    }
}

fn prompt_request(
    call: &NativeMessagesCall<GatewayMessagesConfig>,
) -> PortResult<(Vec<PromptJson>, PromptObject)> {
    serde_json::to_value((&call.messages, &call.optional_request_params))
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(
                MessagesFailure::plain(format!("the messages request is not JSON: {error}"))
                    .into_native(),
            )
        })
}

fn not_built(entry: &'static str) -> NativeMessagesFailure {
    MessagesFailure::with_status(
        500_u16,
        "InternalServerError",
        DispatchError::NotBuilt { entry }.to_string(),
    )
    .into_native()
}

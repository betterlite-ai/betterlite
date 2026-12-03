use std::sync::Arc;

use super::host::GatewayHost;
use super::{GatewayMessagesConfig, GatewaySetupError};
use async_trait::async_trait;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::{
    NativeMessagesCall, NativeMessagesPort, NativeMessagesTarget,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;

mod anthropic;
mod stream;
mod vertex;

type PortResult<T> = Result<T, Box<NativeMessagesFailure>>;

pub(crate) struct GatewayNativePort {
    pub(super) host: Result<Arc<GatewayHost>, Arc<GatewaySetupError>>,
}

#[async_trait]
impl NativeMessagesPort<GatewayMessagesConfig> for GatewayNativePort {
    #[cfg_attr(test, mutants::skip)]
    async fn execute(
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
                let host = self
                    .host
                    .as_ref()
                    .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
                vertex::execute(host, call).await
            }
            GatewayMessagesConfig::Anthropic => {
                let host = self
                    .host
                    .as_ref()
                    .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
                host.anthropic
                    .send(call)
                    .await
                    .map_err(MessagesFailure::into_native)
            }
            GatewayMessagesConfig::Host(host_config) => {
                let host = self
                    .host
                    .as_ref()
                    .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
                anthropic::execute(host, &host_config, call)
                    .await
                    .map_err(|failure| *failure)
            }
        }
    }
}

pub(super) fn prompt_request(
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

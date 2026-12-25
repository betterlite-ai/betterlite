use async_trait::async_trait;
use betterlite_core::api::messages_native_call::MessagesConfigSelector;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::{
    McpExpansion, NativeMessagesCall, NativeMessagesPort,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_core::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest,
};
use betterlite_core::responses_bridge::ModelInfoError;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::ANTHROPIC;
use betterlite_sdk::router_generic::ports::MessagesStreamSource;

use super::RouterMessages;

pub(super) struct RouterSource {
    hidden: HiddenParams,
    model: Option<String>,
}

impl RouterSource {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn new(hidden: HiddenParams, model: Option<String>) -> Self {
        Self { hidden, model }
    }
}

impl MessagesStreamSource for RouterSource {
    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    #[cfg_attr(test, mutants::skip)]
    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    #[cfg_attr(test, mutants::skip)]
    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    #[cfg_attr(test, mutants::skip)]
    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    #[cfg_attr(test, mutants::skip)]
    fn model(&self) -> Option<String> {
        self.model.clone()
    }
}

impl CacheControlHook for RouterMessages {
    #[cfg_attr(test, mutants::skip)]
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        let system = request.system.cloned();
        Ok(CacheControlOutcome {
            system,
            messages: request.messages.to_vec(),
        })
    }
}

impl BridgePolicy for RouterMessages {
    #[cfg_attr(test, mutants::skip)]
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        let mode = None;
        Ok(BridgeOutcome {
            model: request.model.to_owned(),
            mode,
        })
    }
}

impl McpExpansion for RouterMessages {
    #[cfg_attr(test, mutants::skip)]
    fn expands(&self, _tools: &[Json]) -> bool {
        false
    }
}

impl MessagesConfigSelector<()> for RouterMessages {
    #[cfg_attr(test, mutants::skip)]
    fn select(&self, provider: &str, _model: &str) -> Option<()> {
        provider.eq(ANTHROPIC).then_some(())
    }
}

#[async_trait]
impl NativeMessagesPort<()> for RouterMessages {
    #[cfg_attr(test, mutants::skip)]
    async fn execute(
        &self,
        call: NativeMessagesCall<()>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let sent = self.host.send(call).await;
        sent.map_err(MessagesFailure::into_native)
    }
}

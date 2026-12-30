use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_a2a::completion_bridge::SystemSource;
use betterlite_a2a::completion_bridge::dispatch::BridgeEvents;
use betterlite_a2a::completion_bridge::params::BridgeCall;
use betterlite_a2a::completion_bridge::wire::MessageSendParams;
use betterlite_a2a::langflow_config::handle_streaming;
use betterlite_core::agents::json::AgentJson;
use futures_util::StreamExt as _;

use super::super::completion::A2aCompletion;
use super::super::error::A2aProviderError;

// The bridge's stream must outlive the call, so the LangFlow stream owns what it reads from the call
pub(super) struct OwnedCall {
    request_id: String,
    params: MessageSendParams,
    litellm_params: BTreeMap<String, AgentJson>,
    api_base: Option<String>,
    agent_extra_headers: Option<BTreeMap<String, String>>,
}

impl From<&BridgeCall<'_>> for OwnedCall {
    fn from(call: &BridgeCall<'_>) -> Self {
        Self {
            request_id: call.request_id.to_owned(),
            params: call.params.clone(),
            litellm_params: call.litellm_params.clone(),
            api_base: call.api_base.map(str::to_owned),
            agent_extra_headers: call.agent_extra_headers.cloned(),
        }
    }
}

pub(super) fn langflow_stream(
    completion: Arc<A2aCompletion>,
    owned: OwnedCall,
) -> BridgeEvents<'static, A2aProviderError> {
    async_stream::stream! {
        let call = BridgeCall {
            request_id: &owned.request_id,
            params: &owned.params,
            litellm_params: &owned.litellm_params,
            api_base: owned.api_base.as_deref(),
            agent_extra_headers: owned.agent_extra_headers.as_ref(),
        };
        let mut events = handle_streaming(&call, &*completion, SystemSource);
        while let Some(event) = events.next().await {
            yield event.map_err(A2aProviderError::from);
        }
    }
    .boxed()
}

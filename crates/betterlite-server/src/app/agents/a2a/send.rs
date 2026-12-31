use std::sync::Arc;

use async_trait::async_trait;
use betterlite_a2a::agentcore_transform::{AgentCoreError, TransformError};
use betterlite_a2a::client::records::compat::SendMessageRequest;
use betterlite_a2a::completion_bridge::SystemSource;
use betterlite_a2a::completion_bridge::dispatch::{BridgeError, CompletionError};
use betterlite_a2a::langflow_config::LangFlowError;
use betterlite_a2a::send::asend_message;
use betterlite_a2a::send::call::SendCall;
use betterlite_a2a::send::deps::{BridgeDeps, NativeDeps};
use betterlite_a2a::send::error::SendEntryError;
use betterlite_a2a::send_params::v03::MessageSendParamsV03;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::provider::a2a::LiteLLMSendMessageResponse;
use betterlite_logging::logging_state::LoggingState;
use betterlite_server_mcp::agent_endpoints::a2a_routes::ports::{
    AgentSend, PortFailure, SendRequest,
};
use serde::Serialize;
use uuid::Uuid;

use super::runtime::A2aRuntime;
use crate::app::agents::a2a_ports::error::{A2aCompletionError, A2aProviderError};

pub type EntryError = SendEntryError<A2aCompletionError, A2aProviderError>;

// SendMessageRequest(id=..., params=...): the route's v0.3 params become the client's request through their JSON
#[derive(Serialize)]
struct WireRequest<'call> {
    id: &'call AgentJson,
    params: &'call MessageSendParamsV03,
}

pub fn wire_request(
    id: &AgentJson,
    params: &MessageSendParamsV03,
) -> Result<SendMessageRequest, serde_json::Error> {
    serde_json::to_value(WireRequest { id, params }).and_then(serde_json::from_value)
}

// B4814's asend_message over the runtime built at mount; a2a_client is always None, so api_base makes the client
pub struct A2aSend {
    pub runtime: Arc<A2aRuntime>,
}

#[async_trait]
impl AgentSend for A2aSend {
    async fn send(
        &self,
        request: SendRequest,
        logging: &mut LoggingState,
    ) -> Result<LiteLLMSendMessageResponse, PortFailure> {
        let sent = wire_request(&request.request_id, &request.params).map_err(|error| {
            PortFailure::Failed {
                message: error.to_string(),
            }
        })?;
        let call = SendCall {
            a2a_client: None,
            request: sent,
            api_base: request.api_base,
            litellm_params: request.litellm_params,
            agent_id: Some(request.agent_id),
            agent_extra_headers: request
                .agent_extra_headers
                .map(|pairs| pairs.into_iter().collect()),
        };
        let runtime = self.runtime.as_ref();
        let native = NativeDeps {
            http: &runtime.http,
            environment: &runtime.environment,
            tls: &runtime.tls,
            counter: &runtime.counter,
            trace_ids: &|| Uuid::new_v4().to_string(),
        };
        let mut source = SystemSource;
        let mut bridge = BridgeDeps {
            completion: runtime.providers.completion.as_ref(),
            providers: &runtime.providers,
            source: &mut source,
        };
        asend_message(call, Some(logging), &native, &mut bridge)
            .await
            .map_err(port_failure)
    }

    // no call wrapper parks a success log for asend_message here, so there is nothing to release
    fn enqueue_deferred(&self, _logging: &mut LoggingState) {}
}

#[must_use]
pub fn port_failure(error: EntryError) -> PortFailure {
    let message = error.to_string();
    if is_bad_request(&error) {
        PortFailure::BadRequest { message }
    } else {
        PortFailure::Failed { message }
    }
}

// litellm.BadRequestError reaches the route from the completion call and from AgentCore's session id check
fn is_bad_request(error: &EntryError) -> bool {
    match error {
        SendEntryError::Bridge(BridgeError::Completion(completion)) => {
            matches!(
                completion,
                CompletionError::Completion(A2aCompletionError::BadRequest(_))
            )
        }
        SendEntryError::Bridge(BridgeError::Provider(provider)) => match provider {
            A2aProviderError::AgentCore(agentcore) => matches!(
                **agentcore,
                AgentCoreError::Transform(TransformError::SessionId { .. })
            ),
            A2aProviderError::LangFlow(langflow) => matches!(
                **langflow,
                LangFlowError::Completion(CompletionError::Completion(
                    A2aCompletionError::BadRequest(_)
                ))
            ),
            A2aProviderError::PydanticAI(_)
            | A2aProviderError::Watsonx(_)
            | A2aProviderError::Params(_)
            | A2aProviderError::Encode(_)
            | A2aProviderError::Delivery => false,
        },
        SendEntryError::Call(_) => false,
    }
}

use std::error::Error;

use async_trait::async_trait;
use betterlite_a2a::send_params::v03::MessageSendParamsV03;
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::provider::a2a::LiteLLMSendMessageResponse;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::AgentParams;
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use thiserror::Error;

// What a collaborator raised, sorted the way invoke_agent_a2a's except branches tell errors apart
#[derive(Debug, Error)]
pub enum PortFailure {
    // an HTTPException: it passes through as {"detail": ...} and skips the failure hook
    #[error("{detail}")]
    Http { status: u16, detail: AgentJson },
    // litellm.BadRequestError, which answers -32602 with 400
    #[error("{message}")]
    BadRequest { message: String },
    #[error("{message}")]
    Failed { message: String },
}

// B8231's get_agent_with_read_through over the registry and the agents read-through, by id or by name
#[async_trait]
pub trait AgentFinder: Send + Sync {
    async fn agent(&self, agent_id: &str) -> Option<AgentResponse>;
}

// B4780's is_agent_allowed for the caller's key
#[async_trait]
pub trait AgentGate: Send + Sync {
    async fn is_allowed(
        &self,
        agent_id: &str,
        key: &UserAPIKeyAuth,
    ) -> Result<bool, AgentAccessError>;
}

// B4814's asend_message arguments; the request id is "" when the body carried none
pub struct SendRequest {
    pub request_id: AgentJson,
    pub params: MessageSendParamsV03,
    pub model: String,
    pub api_base: Option<String>,
    pub litellm_params: AgentParams,
    pub agent_id: String,
    pub metadata: AgentJson,
    pub proxy_server_request: Option<AgentJson>,
    pub agent_extra_headers: Option<HeaderPairs>,
}

#[async_trait]
pub trait AgentSend: Send + Sync {
    async fn send(
        &self,
        request: SendRequest,
        logging: &mut LoggingState,
    ) -> Result<LiteLLMSendMessageResponse, PortFailure>;

    // LiteLLM's _enqueue_deferred_logging, the success log the call wrapper parked because the route deferred it
    fn enqueue_deferred(&self, logging: &mut LoggingState);
}

// B8394's ProxyLogging.post_call_success_hook; the response goes in and comes back as its JSON
#[async_trait]
pub trait SuccessHook: Send + Sync {
    async fn post_call_success(
        &self,
        key: &UserAPIKeyAuth,
        data: &mut JsonMap,
        response: AgentJson,
    ) -> Result<AgentJson, PortFailure>;
}

// B8395's ProxyLogging.post_call_failure_hook; the route ignores whatever it raises
#[async_trait]
pub trait FailureHook: Send + Sync {
    async fn post_call_failure(
        &self,
        key: &UserAPIKeyAuth,
        request_data: &mut JsonMap,
        error: &(dyn Error + Send + Sync),
    );
}

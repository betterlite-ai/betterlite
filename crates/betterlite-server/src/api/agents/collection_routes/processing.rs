use async_trait::async_trait;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::key::PreCallKey;
use crate::pre_call::route_type::RouteType;

// the five managed agent operations, one per LiteLLM handler; the processing picks its SDK call by this
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentOperation {
    Create,
    List,
    Get,
    Delete,
    ListVersions,
}

impl AgentOperation {
    // each of the five LiteLLM handlers reports its own route_type to base_process_llm_request
    #[must_use]
    pub const fn route_type(self) -> RouteType {
        match self {
            Self::Create => RouteType::CreateAgent,
            Self::List => RouteType::ListAgents,
            Self::Get => RouteType::GetAgent,
            Self::Delete => RouteType::DeleteAgent,
            Self::ListVersions => RouteType::ListAgentVersions,
        }
    }
}

// what base_process_llm_request reads per call; the proxy globals it also reads arrive with the port's construction
pub struct AgentCall<'call, K> {
    pub data: &'call JsonMap,
    pub logging: LoggingState,
    pub request: &'call Parts,
    pub key: &'call K,
    pub operation: AgentOperation,
    pub version: &'call str,
}

// LiteLLM's base_process_llm_request and _handle_llm_api_exception; the route wraps its call in the same try/except
#[async_trait]
pub trait AgentRequestProcessing<K: PreCallKey>: Send + Sync {
    async fn process(&self, call: AgentCall<'_, K>) -> Result<Response, PreCallFailure>;

    async fn handle_exception(&self, failure: PreCallFailure, data: &JsonMap, key: &K) -> Response;
}

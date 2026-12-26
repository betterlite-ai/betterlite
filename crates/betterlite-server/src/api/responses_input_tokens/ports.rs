use std::sync::Arc;

use async_trait::async_trait;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCall;
use crate::state::ServerState;
use crate::utility_routes::{
    TokenCountRequest, TokenCountResponse, UtilityRouteError, token_counter,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authentication {
    Required,
    Optional,
}

// Everything both adapters read, built once when the router is mounted; tests and the oracle swap the ports
pub struct ResponsesInputTokensState {
    pub limits: ApiLimits,
    pub request_body: RequestBodySettings,
    pub authentication: Authentication,
    pub version: String,
    pub cache: Option<Arc<ToolCallStore>>,
    pub pre_call: Arc<dyn PreCall<MessagesKey>>,
    pub compact: Arc<dyn CompactProcessing>,
    pub counter: Arc<dyn InputTokensCounter>,
}

// The arguments compact_response hands B014's base_process_llm_request
pub struct CompactCall<'call> {
    pub data: &'call JsonMap,
    pub logging: LoggingState,
    pub request: &'call Parts,
    pub key: &'call UserAPIKeyAuth,
    pub route_type: RouteType,
    pub version: &'call str,
    pub model: Option<&'call str>,
}

// B014's base_process_llm_request and _handle_llm_api_exception behind one port
#[async_trait]
pub trait CompactProcessing: Send + Sync {
    async fn process(&self, call: CompactCall<'_>) -> Result<Response, PreCallFailure>;

    async fn handle_exception(
        &self,
        failure: PreCallFailure,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
    ) -> Response;
}

// B196's token_counter, awaited with call_endpoint=true by the input-token adapter
#[async_trait]
pub trait InputTokensCounter: Send + Sync {
    async fn count(
        &self,
        request: &TokenCountRequest,
        call_endpoint: bool,
    ) -> Result<TokenCountResponse, UtilityRouteError>;
}

pub struct ServerTokenCounter {
    pub server: Arc<ServerState>,
}

#[async_trait]
impl InputTokensCounter for ServerTokenCounter {
    async fn count(
        &self,
        request: &TokenCountRequest,
        call_endpoint: bool,
    ) -> Result<TokenCountResponse, UtilityRouteError> {
        token_counter(&self.server, request, call_endpoint).await
    }
}

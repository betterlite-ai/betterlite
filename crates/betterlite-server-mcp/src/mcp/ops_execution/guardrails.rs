use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::tools::result::CallToolResult;

use crate::mcp::ops_execution::types::RequestData;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

// LiteLLM's proxy_logging_obj.post_mcp_call_hook: it may rewrite the result or reject the call
#[async_trait]
pub trait PostCallGuardrails: Send + Sync {
    async fn post_mcp_call(
        &self,
        result: CallToolResult,
        request_data: &RequestData,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<CallToolResult, ProxyHookError>;
}

pub struct AllowAll;

#[async_trait]
impl PostCallGuardrails for AllowAll {
    async fn post_mcp_call(
        &self,
        result: CallToolResult,
        _request_data: &RequestData,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<CallToolResult, ProxyHookError> {
        Ok(result)
    }
}

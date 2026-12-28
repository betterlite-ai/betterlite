mod tests;

use super::direct::Details;
use async_trait::async_trait;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::{
    hook_payloads::GuardrailContext,
    ops_execution::{
        logging::ToolCallLog,
        types::RequestData,
        virtual_dispatch::{
            VirtualLogging, VirtualLoggingRequest, VirtualProxyCall, VirtualToolCall, VirtualTools,
        },
    },
    search_handlers::{
        error::SearchHandlerError,
        handle_agent_search, handle_mcp_proxy_tool, handle_mcp_tool_call, handle_mcp_tool_search,
        handle_skill_search,
        types::{
            AgentSearchRequest, HandlerContext, McpToolSearchRequest, ProxyToolRequest,
            SkillSearchRequest, ToolCallRequest,
        },
    },
};
use std::{
    convert::Infallible,
    sync::{Mutex, OnceLock},
};

pub(super) struct Virtual<'call> {
    pub context: HandlerContext<'call>,
    pub guardrails: Option<&'call GuardrailContext>,
}

type Reply = Result<CallToolResult, SearchHandlerError>;

#[async_trait]
impl VirtualTools for Virtual<'_> {
    async fn proxy(&self, request: VirtualProxyCall<'_>) -> Reply {
        let input = ProxyToolRequest {
            name: request.name,
            arguments: request.arguments,
        };
        handle_mcp_proxy_tool(input, &self.context).await
    }
    async fn tool_search(&self, request: McpToolSearchRequest<'_>) -> Reply {
        handle_mcp_tool_search(request, &self.context).await
    }
    async fn agent_search(&self, request: AgentSearchRequest<'_>) -> Reply {
        handle_agent_search(request, &self.context).await
    }
    async fn skill_search(&self, request: SkillSearchRequest<'_>) -> Reply {
        handle_skill_search(request, &self.context).await
    }
    async fn tool_call(&self, request: VirtualToolCall<'_>) -> Reply {
        let input = ToolCallRequest {
            tool_name: request.tool_name,
            arguments: request.arguments,
            requested_server_id: None,
            guardrail_context: self.guardrails,
        };
        handle_mcp_tool_call(input, &self.context).await
    }
}

// REST owns the success and failure callbacks. The nested dispatch only needs the tool details.
#[async_trait]
impl VirtualLogging for Virtual<'_> {
    type Error = Infallible;
    async fn build(
        &self,
        request: VirtualLoggingRequest<'_>,
    ) -> Result<Box<dyn ToolCallLog>, Self::Error> {
        let mut data = RequestData::new();
        data.insert("name".to_owned(), Json::Text(request.name.to_owned()));
        data.insert(
            "arguments".to_owned(),
            Json::Object(request.arguments.clone()),
        );
        if let Some(context) = self.guardrails {
            data.insert(
                "metadata".to_owned(),
                Json::Object(context.metadata.clone()),
            );
        }
        Ok(Box::new(Details {
            data: Mutex::new(data),
            snapshot: OnceLock::new(),
        }))
    }
}

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::{
    rest_access::headers::McpRequestHeaders, wire_compat::tool_outcome::WireCompat,
};
use betterlite_server_mcp::mcp::{
    ops_gateway::context::{OperationContext, PrepareInput, prepare_context},
    upstream_auth::Headers,
};

pub(super) fn gateway_context(
    auth: &UserAPIKeyAuth,
    headers: &McpRequestHeaders,
    oauth: &Headers,
    client_ip: Option<&str>,
) -> OperationContext {
    prepare_context(PrepareInput {
        user_api_key_auth: Some(auth.clone()),
        mcp_auth_header: headers.mcp_auth_header.clone(),
        mcp_servers: None,
        mcp_server_auth_headers: Some(headers.server_auth_headers.clone()),
        oauth2_headers: Some(oauth.clone()),
        raw_headers: Some(headers.raw_headers.clone()),
        client_ip: client_ip.map(str::to_owned),
        mcp_proxy_mode: false,
        wire_compat: WireCompat::Legacy,
        protocol_version: None,
    })
}

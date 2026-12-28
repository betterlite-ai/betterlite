mod tests;

use super::direct::Details;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::{
    client::tools::result::{CallToolResult, ToolCallResult},
    rest_access::headers::McpRequestHeaders,
    server_record::MCPServer,
    wire_compat::tool_outcome::ToolOutcome,
};
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    catalog_guard::types::MCPTool,
    hook_payloads::GuardrailContext,
    ops_execution::{
        error::USER_NOT_ALLOWED,
        logging::ToolCallLog,
        types::{RequestData, sanitized_request_data},
        virtual_dispatch::{
            VirtualLogging, VirtualLoggingRequest, VirtualProxyCall, VirtualToolCall, VirtualTools,
        },
    },
    ops_gateway::{
        backend::{
            ExecuteCall, GatewayBackend, ListingCall, RequestCredentials, ScopedCall,
            context_headers,
        },
        context::OperationContext,
        error::{GatewayError, http_detail_message},
    },
    search_handlers::{
        error::SearchHandlerError,
        handle_agent_search, handle_mcp_proxy_tool, handle_mcp_tool_call, handle_mcp_tool_search,
        handle_skill_search,
        ports::{McpDenial, McpOperations, SearchPortError as Error, ToolExecution},
        types::{
            AgentSearchRequest, CallerScope, HandlerContext, McpRequestScope, McpToolSearchRequest,
            ProxyToolRequest, SkillSearchRequest, ToolCallRequest,
        },
    },
    upstream_auth::Headers,
};
use chrono::Utc;
use std::{
    convert::Infallible,
    sync::{Mutex, OnceLock},
};
use tokio::sync::OnceCell;

pub(super) struct Virtual<'call> {
    pub context: HandlerContext<'call>,
    pub guardrails: Option<&'call GuardrailContext>,
}

type Reply = Result<CallToolResult, SearchHandlerError>;

#[async_trait]
impl VirtualTools for Virtual<'_> {
    async fn proxy(&self, request: VirtualProxyCall<'_>) -> Reply {
        let VirtualProxyCall {
            name, arguments, ..
        } = request;
        let input = ProxyToolRequest { name, arguments };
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
impl VirtualLogging for Gateway<'_> {
    type Error = Infallible;
    async fn build(
        &self,
        _request: VirtualLoggingRequest<'_>,
    ) -> Result<Box<dyn ToolCallLog>, Self::Error> {
        Ok(Box::new(Details {
            data: Mutex::new(sanitized_request_data(&self.data)),
            snapshot: OnceLock::new(),
        }))
    }
}

pub(super) fn gateway_context(
    auth: &UserAPIKeyAuth,
    headers: &McpRequestHeaders,
    oauth: &Headers,
    client_ip: Option<&str>,
) -> OperationContext {
    let raw_headers = headers.raw_headers.clone().into_iter().collect();
    OperationContext {
        user_api_key_auth: Some(auth.clone()),
        mcp_auth_header: headers.mcp_auth_header.clone(),
        mcp_server_auth_headers: Some(headers.server_auth_headers.clone()),
        oauth2_headers: Some(oauth.clone()),
        raw_headers,
        client_ip: client_ip.map(str::to_owned),
        ..OperationContext::default()
    }
}
pub(super) struct Gateway<'call> {
    pub backend: &'call dyn GatewayBackend,
    pub context: OperationContext,
    pub servers: OnceCell<Vec<MCPServer>>,
    pub data: RequestData,
}

fn port_error(error: GatewayError) -> Error {
    let detail = if let GatewayError::Http { detail, .. } = error {
        http_detail_message(&detail)
    } else {
        error.to_string()
    };
    Error { detail }
}

#[async_trait]
impl McpOperations for Gateway<'_> {
    async fn list_mcp_tools(
        &self,
        _caller: &CallerScope,
        _scope: &McpRequestScope,
        proxy_mode: bool,
    ) -> Result<Vec<MCPTool>, Error> {
        let call = ListingCall {
            headers: context_headers(&self.context),
            names: self.context.mcp_servers.as_deref(),
            client_ip: self.context.client_ip.as_deref(),
            proxy_mode,
        };
        let listing = self.backend.list_tools(call, false).await;
        Ok(listing.map_err(port_error)?.tools)
    }
    async fn get_allowed_mcp_servers(
        &self,
        _caller: &CallerScope,
        _scope: &McpRequestScope,
    ) -> Result<Vec<String>, Error> {
        let call = ScopedCall::from_context(&self.context);
        let resolve = || self.backend.request_scope(call);
        let result = self.servers.get_or_try_init(resolve).await;
        let allowed = result.map_err(port_error)?;
        let ids = allowed.iter().map(|server| server.fields.server_id.clone());
        Ok(ids.collect())
    }

    async fn raise_denied_scoped_mcp_access(
        &self,
        _caller: &CallerScope,
        _scope: &McpRequestScope,
        names: &[String],
    ) -> McpDenial {
        let call = ScopedCall {
            names: Some(names),
            ..ScopedCall::from_context(&self.context)
        };
        let detail = port_error(self.backend.denial(call).await).detail;
        McpDenial { detail }
    }
    async fn execute_mcp_tool(&self, call: ToolExecution<'_>) -> Result<ToolOutcome, Error> {
        let allowed = self.servers.get().map(Vec::as_slice).unwrap_or_default();
        let ids = allowed.iter().map(|server| &server.fields.server_id);
        if allowed.is_empty() || !ids.eq(call.allowed_servers) {
            return Err(Error {
                detail: USER_NOT_ALLOWED.to_owned(),
            });
        }
        let arguments = convert(call.arguments).map_err(|error| Error {
            detail: error.to_string(),
        })?;
        let request = ExecuteCall {
            name: call.tool_name,
            arguments: &arguments,
            allowed_servers: allowed,
            requested_server_id: call.requested_server_id.map(str::to_owned),
            credentials: RequestCredentials::from_context(&self.context),
            guardrail_context: call.guardrail_context,
            request_data: &self.data,
            wire_compat: self.context.wire_compat,
            start_time: Utc::now().fixed_offset(),
        };
        match self.backend.execute_tool(request, None).await {
            Ok(ToolCallResult::Complete(result)) => Ok(ToolOutcome::Complete(result)),
            Ok(ToolCallResult::InputRequired(result)) => Ok(ToolOutcome::InputRequired(result)),
            Err(error) => Err(port_error(error)),
        }
    }
}

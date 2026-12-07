use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use chrono::Utc;

use super::GatewayOperations;
use crate::mcp::ops_execution::types::RequestData;
use crate::mcp::ops_execution::virtual_dispatch::VirtualCall;
use crate::mcp::ops_gateway::backend::{
    EnrichCall, ExecuteCall, GatewayBackend, ScopedCall, ToolCall,
};
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::{GatewayError, tool_call_failure};
use crate::mcp::ops_gateway::operation::{AuthorizedCall, CallToolParams};
use crate::mcp::ops_gateway::results::GatewayResult;

const TOOL_NOT_ALLOWED: &str = "User not allowed to call this tool.";

impl<Backend: GatewayBackend> GatewayOperations<Backend> {
    // _execute_mcp_server_tool_call: every failure below turns into an isError result, never an error
    pub(super) async fn call_tool_operation(
        &self,
        params: &CallToolParams,
        context: &OperationContext,
    ) -> GatewayResult {
        let result = match self.execute_call(params, context).await {
            Ok(result) => result,
            Err(error) => tool_call_failure(&error),
        };
        GatewayResult::ToolCall(result)
    }

    async fn execute_call(
        &self,
        params: &CallToolParams,
        context: &OperationContext,
    ) -> Result<ToolCallResult, GatewayError> {
        if let Some(reply) = self.virtual_reply(params, context).await? {
            return Ok(ToolCallResult::Complete(reply));
        }
        let request_data = self.call_request_data(params, context).await?;
        // Python raises the missing-arguments 400 before it resolves any server
        let allowed = match params.arguments.as_ref() {
            Some(_arguments) => self.resolve_call_servers(context).await?,
            None => Vec::new(),
        };
        let call = ToolCall {
            name: &params.name,
            arguments: params.arguments.as_ref(),
            allowed_servers: &allowed,
            auth: context.user_api_key_auth.as_ref(),
            mcp_auth_header: context.mcp_auth_header.as_ref(),
            server_auth_headers: context.mcp_server_auth_headers.as_ref(),
            oauth2_headers: context.oauth2_headers.as_ref(),
            raw_headers: context.raw_headers.as_slice(),
            client_ip: context.client_ip.as_deref(),
            request_data: &request_data,
            wire_compat: context.wire_compat,
            start_time: Utc::now().fixed_offset(),
        };
        self.backend
            .call_tool(call, self.host_progress_callback.as_deref())
            .await
    }

    // _dispatch_virtual_mcp_tool before any server is resolved
    async fn virtual_reply(
        &self,
        params: &CallToolParams,
        context: &OperationContext,
    ) -> Result<Option<CallToolResult>, GatewayError> {
        let call = VirtualCall {
            name: &params.name,
            arguments: params.arguments.as_ref(),
            auth: context.user_api_key_auth.as_ref(),
            raw_headers: context.raw_headers.as_slice(),
            client_ip: context.client_ip.as_deref(),
            mcp_proxy_mode: context.mcp_proxy_mode,
            start_time: Utc::now().fixed_offset(),
        };
        self.backend.dispatch_virtual(call).await
    }

    // The body call_mcp_tool logs with: the call fields, the trace ids and add_litellm_data_to_request
    async fn call_request_data(
        &self,
        params: &CallToolParams,
        context: &OperationContext,
    ) -> Result<RequestData, GatewayError> {
        let body = call_body(params, context);
        let Some(auth) = context.user_api_key_auth.as_ref() else {
            return Ok(call_logging_data(body));
        };
        let enriched = self
            .backend
            .enrich_logging(EnrichCall {
                body,
                auth,
                raw_headers: context.raw_headers.as_slice(),
                client_ip: context.client_ip.as_deref(),
            })
            .await?;
        Ok(call_logging_data(enriched))
    }

    // call_mcp_tool's own resolution: the union without the client-IP filter, then the requested names
    async fn resolve_call_servers(
        &self,
        context: &OperationContext,
    ) -> Result<Vec<MCPServer>, GatewayError> {
        let allowed = self
            .backend
            .call_scope(ScopedCall::from_context(context))
            .await?;
        if !allowed.is_empty() {
            return Ok(allowed);
        }
        let names_requested = context
            .mcp_servers
            .as_ref()
            .is_some_and(|names| !names.is_empty());
        if names_requested {
            return Err(self.backend.denial(ScopedCall::from_context(context)).await);
        }
        Err(GatewayError::Http {
            status: 403,
            detail: JsonValue::String(TOOL_NOT_ALLOWED.to_owned()),
        })
    }

    // The GatewayOperations AuthorizedToolCall arm: _execute_mcp_tool raises, so execute passes the error on
    pub(super) async fn authorized_operation(
        &self,
        operation: &AuthorizedCall,
        context: &OperationContext,
    ) -> Result<GatewayResult, GatewayError> {
        let requested = requested_server_id(&operation.logging_data);
        let call = ExecuteCall {
            name: &operation.name,
            arguments: &operation.arguments,
            allowed_servers: &operation.allowed_mcp_servers,
            requested_server_id: requested.as_deref(),
            auth: context.user_api_key_auth.as_ref(),
            mcp_auth_header: context.mcp_auth_header.as_ref(),
            server_auth_headers: context.mcp_server_auth_headers.as_ref(),
            oauth2_headers: context.oauth2_headers.as_ref(),
            raw_headers: context.raw_headers.as_slice(),
            client_ip: context.client_ip.as_deref(),
            guardrail_context: operation.guardrail_context.as_ref(),
            request_data: &operation.logging_data,
            wire_compat: context.wire_compat,
            start_time: operation.start_time,
        };
        let result = self
            .backend
            .execute_tool(call, operation.host_progress_callback.as_deref())
            .await?;
        Ok(GatewayResult::ToolCall(result))
    }
}

// body_data in LiteLLM: name, arguments and the trace and session ids from the headers
fn call_body(params: &CallToolParams, context: &OperationContext) -> RequestData {
    let mut body = RequestData::new();
    body.insert("name".to_owned(), Json::Text(params.name.clone()));
    let arguments = params
        .arguments
        .as_ref()
        .map_or(Json::Null, |arguments| Json::Object(arguments.clone()));
    body.insert("arguments".to_owned(), arguments);
    if let Some(chain_id) = context.chain_id() {
        body.insert("litellm_trace_id".to_owned(), Json::Text(chain_id.clone()));
        body.insert("litellm_session_id".to_owned(), Json::Text(chain_id));
    }
    body
}

// call_mcp_tool binds name and arguments to its own parameters, so only the rest reaches its kwargs
fn call_logging_data(data: RequestData) -> RequestData {
    data.into_iter()
        .filter(|(key, _value)| key != "name" && key != "arguments")
        .collect()
}

fn requested_server_id(logging_data: &RequestData) -> Option<String> {
    match logging_data.get("requested_server_id") {
        Some(Json::Text(text)) if !text.is_empty() => Some(text.clone()),
        Some(
            Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::List(_)
            | Json::Object(_),
        )
        | None => None,
    }
}

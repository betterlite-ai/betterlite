use std::error::Error as StdError;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use chrono::{DateTime, FixedOffset, Utc};
use secrecy::SecretString;

use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::ops_auth::byok::CredentialRead;
use crate::mcp::ops_execution::error::ExecutionError;
use crate::mcp::ops_execution::execute::Operations;
use crate::mcp::ops_execution::guardrails::PostCallGuardrails;
use crate::mcp::ops_execution::local::LocalTools;
use crate::mcp::ops_execution::logging::{
    LogError, ToolCallLog, fire_mcp_tool_call_failure_logging, fire_mcp_tool_call_logging,
};
use crate::mcp::ops_execution::managed::ManagedTools;
use crate::mcp::ops_execution::route::Routing;
use crate::mcp::ops_execution::types::{Call, CallFailure, RequestData};
use crate::mcp::ops_execution::warm_up::ToolWarmUp;
use crate::mcp::upstream_auth::{Headers, RawHeaders};

const MISSING_ARGUMENTS: &str = "Request arguments are required";

// LiteLLM's call_mcp_tool: the allowed servers are resolved by the caller, which owns the scoping denial
pub struct CallToolRequest<'call> {
    pub name: &'call str,
    pub arguments: Option<&'call ToolArguments>,
    pub allowed_servers: &'call [MCPServer],
    pub requested_server_id: Option<&'call str>,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub mcp_auth_header: Option<SecretString>,
    pub server_auth_headers: Option<&'call ServerAuthHeaders>,
    pub oauth2_headers: Option<&'call Headers>,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
    pub root_path: &'call str,
    pub scalar_root_path: &'call str,
    pub guardrail_context: Option<&'call GuardrailContext>,
    pub request_data: &'call RequestData,
    pub wire_compat: WireCompat,
    pub start_time: DateTime<FixedOffset>,
}

impl<Route, Managed, Local, Post, Log, Warm, Store, Access>
    Operations<'_, Route, Managed, Local, Post, Log, Warm, Store, Access>
where
    Route: Routing,
    Managed: ManagedTools,
    Local: LocalTools,
    Post: PostCallGuardrails,
    Log: ToolCallLog,
    Warm: ToolWarmUp,
    Store: CredentialRead,
    Access: StdError + Send + Sync + 'static,
{
    pub async fn call_mcp_tool(
        &self,
        request: CallToolRequest<'_>,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        match self.run_call(&request).await {
            Ok(ToolCallResult::InputRequired(result)) => {
                self.log.suppress_completed_success();
                Ok(ToolCallResult::InputRequired(result))
            }
            Ok(ToolCallResult::Complete(result)) => self.fire_success(&request, result).await,
            Err(error) => {
                self.fire_failure(&request, &error).await;
                Err(error)
            }
        }
    }

    async fn run_call(
        &self,
        request: &CallToolRequest<'_>,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        let Some(arguments) = request.arguments else {
            return Err(ExecutionError::bad_request(MISSING_ARGUMENTS));
        };
        if request.allowed_servers.is_empty() {
            return Err(ExecutionError::user_not_allowed());
        }
        self.execute_mcp_tool(Call {
            name: request.name,
            arguments,
            allowed_servers: request.allowed_servers,
            requested_server_id: request.requested_server_id,
            auth: request.auth,
            mcp_auth_header: request.mcp_auth_header.clone(),
            server_auth_headers: request.server_auth_headers,
            oauth2_headers: request.oauth2_headers,
            raw_headers: request.raw_headers,
            client_ip: request.client_ip,
            root_path: request.root_path,
            scalar_root_path: request.scalar_root_path,
            guardrail_context: request.guardrail_context,
            request_data: request.request_data,
            wire_compat: request.wire_compat,
            start_time: request.start_time,
        })
        .await
    }

    async fn fire_success(
        &self,
        request: &CallToolRequest<'_>,
        result: CallToolResult,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        let end = Utc::now().fixed_offset();
        match fire_mcp_tool_call_logging(
            &self.log,
            result,
            request.start_time,
            end,
            request.auth,
            request.request_data,
        )
        .await
        {
            Ok(result) => Ok(ToolCallResult::Complete(result)),
            Err(LogError::Guardrail(error)) => Err(ExecutionError::Guardrail(error)),
            Err(LogError::Cancelled) => Err(ExecutionError::Cancelled),
            Err(LogError::Failed(message)) => {
                Err(ExecutionError::internal("LoggingError", message))
            }
        }
    }

    async fn fire_failure(&self, request: &CallToolRequest<'_>, error: &ExecutionError<Access>) {
        let end = Utc::now().fixed_offset();
        let failure = CallFailure::new(error.error_type(), &error.to_string(), "");
        fire_mcp_tool_call_failure_logging(
            &self.log,
            &failure,
            request.start_time,
            end,
            request.auth,
            request.request_data,
        )
        .await;
    }
}

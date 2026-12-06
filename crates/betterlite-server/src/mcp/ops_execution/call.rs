use std::error::Error as StdError;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use chrono::{DateTime, FixedOffset, Utc};
use secrecy::SecretString;

use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::ops_auth::byok::CredentialRead;
use crate::mcp::ops_execution::error::{ExecutionError, ToolResult, USER_NOT_ALLOWED};
use crate::mcp::ops_execution::execute::Operations;
use crate::mcp::ops_execution::guardrails::PostCallGuardrails;
use crate::mcp::ops_execution::local::LocalTools;
use crate::mcp::ops_execution::logging::{
    LogError, ToolCallLog, fire_failure_logging, fire_mcp_tool_call_logging,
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

impl<'call> CallToolRequest<'call> {
    // LiteLLM's two checks before execute_mcp_tool: arguments are required and some server must be allowed
    fn to_call<Access>(&self) -> Result<Call<'call>, ExecutionError<Access>>
    where
        Access: StdError + Send + Sync + 'static,
    {
        let Some(arguments) = self.arguments else {
            return Err(ExecutionError::http(
                400,
                JsonValue::String(MISSING_ARGUMENTS.to_owned()),
            ));
        };
        if self.allowed_servers.is_empty() {
            return Err(ExecutionError::http(
                403,
                JsonValue::String(USER_NOT_ALLOWED.to_owned()),
            ));
        }
        Ok(Call {
            name: self.name,
            arguments,
            allowed_servers: self.allowed_servers,
            requested_server_id: self.requested_server_id,
            auth: self.auth,
            mcp_auth_header: self.mcp_auth_header.clone(),
            server_auth_headers: self.server_auth_headers,
            oauth2_headers: self.oauth2_headers,
            raw_headers: self.raw_headers,
            client_ip: self.client_ip,
            root_path: self.root_path,
            scalar_root_path: self.scalar_root_path,
            guardrail_context: self.guardrail_context,
            request_data: self.request_data,
            wire_compat: self.wire_compat,
            start_time: self.start_time,
        })
    }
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
    pub async fn call_mcp_tool(&self, request: CallToolRequest<'_>) -> ToolResult<Access> {
        let call = match request.to_call() {
            Ok(call) => call,
            Err(error) => {
                self.fire_failure(&request, &error).await;
                return Err(error);
            }
        };
        match self.execute_mcp_tool(call).await {
            Ok(ToolCallResult::InputRequired(result)) => {
                self.log.suppress_completed_success();
                Ok(ToolCallResult::InputRequired(result))
            }
            Ok(ToolCallResult::Complete(result)) => {
                let result = self.logged_success(&request, result).await?;
                Ok(ToolCallResult::Complete(result))
            }
            Err(error) => {
                self.fire_failure(&request, &error).await;
                Err(error)
            }
        }
    }

    async fn logged_success(
        &self,
        request: &CallToolRequest<'_>,
        result: CallToolResult,
    ) -> Result<CallToolResult, ExecutionError<Access>> {
        fire_mcp_tool_call_logging(
            &self.log,
            result,
            request.start_time,
            Utc::now().fixed_offset(),
            request.auth,
            request.request_data,
        )
        .await
        .map_err(log_error)
    }

    async fn fire_failure(&self, request: &CallToolRequest<'_>, error: &ExecutionError<Access>) {
        let error_type = match error {
            ExecutionError::Http { .. }
            | ExecutionError::PreCheck(_)
            | ExecutionError::Access(_) => "HTTPException",
            ExecutionError::UpstreamAuth(_) => "MCPUpstreamAuthError",
            ExecutionError::Guardrail(_) => "GuardrailRaisedException",
            ExecutionError::Log(_) => "LoggingError",
            ExecutionError::Cancelled => "CancelledError",
            ExecutionError::Internal { error_type, .. } => error_type.as_str(),
        };
        let failure = CallFailure::new(error_type, &error.to_string(), "");
        fire_failure_logging(
            &self.log,
            &failure,
            request.start_time,
            Utc::now().fixed_offset(),
            request.auth,
            request.request_data,
        )
        .await;
    }
}

fn log_error<Access>(failure: LogError) -> ExecutionError<Access>
where
    Access: StdError + Send + Sync + 'static,
{
    match failure {
        LogError::Guardrail(hook) => ExecutionError::Guardrail(hook),
        LogError::Cancelled => ExecutionError::Cancelled,
        LogError::Failed(message) => ExecutionError::internal("LoggingError", message),
    }
}

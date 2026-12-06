use std::error::Error as StdError;

use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, TextContent, ToolCallResult,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::result_conversion::complete_call_tool_result;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

use crate::mcp::ops_auth::byok::CredentialRead;
use crate::mcp::ops_execution::calls::CallContext;
use crate::mcp::ops_execution::error::{ExecutionError, ToolResult};
use crate::mcp::ops_execution::execute::Operations;
use crate::mcp::ops_execution::guardrails::PostCallGuardrails;
use crate::mcp::ops_execution::helpers::server_name;
use crate::mcp::ops_execution::local::{LocalCall, LocalToolError, LocalTools};
use crate::mcp::ops_execution::logging::ToolCallLog;
use crate::mcp::ops_execution::managed::{ManagedCall, ManagedError, ManagedTools};
use crate::mcp::ops_execution::route::{Routed, Routing};
use crate::mcp::ops_execution::types::Call;
use crate::mcp::ops_execution::warm_up::ToolWarmUp;

// What _execute_mcp_tool's branch selection hands to the chosen handler
pub(super) struct BranchCall<'call> {
    pub call: &'call Call<'call>,
    pub routed: &'call Routed,
    pub header: Option<SecretString>,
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
    pub(super) async fn local_branch(&self, branch: BranchCall<'_>) -> ToolResult<Access> {
        let BranchCall {
            call,
            routed,
            header,
        } = branch;
        let server = required_server(routed)?;
        self.run_local(call, routed, server, &routed.name, header)
            .await
    }

    pub(super) async fn legacy_branch(&self, branch: BranchCall<'_>) -> ToolResult<Access> {
        let BranchCall {
            call,
            routed,
            header,
        } = branch;
        let name = routed.original_tool_name.as_str();
        if !self.local.exposes(name) {
            return self.local_without_hooks(call, name, header).await;
        }
        let Some(server) = prefix_server(call, routed) else {
            return Err(ExecutionError::server_unavailable(name));
        };
        self.run_local(call, routed, server, name, header).await
    }

    // The local registry lookup found the tool: pre-call checks run against its resolved server
    async fn run_local<'call>(
        &self,
        call: &'call Call<'call>,
        routed: &'call Routed,
        server: &'call MCPServer,
        name: &'call str,
        header: Option<SecretString>,
    ) -> ToolResult<Access> {
        let resolved = server_name(server, &routed.server_name);
        let arguments = self
            .hooked_arguments(call, server, &routed.original_tool_name, resolved)
            .await?;
        let request = LocalCall {
            context: CallContext::from_call(call, header),
            name,
            arguments,
            server: Some(server),
        };
        self.local_response(request, call.wire_compat).await
    }

    // The fallback path only runs the checks when the bare name is in the registry; otherwise the handler reports 404
    async fn local_without_hooks(
        &self,
        call: &Call<'_>,
        name: &str,
        header: Option<SecretString>,
    ) -> ToolResult<Access> {
        let request = LocalCall {
            context: CallContext::from_call(call, header),
            name,
            arguments: call.arguments.clone(),
            server: None,
        };
        self.local_response(request, call.wire_compat).await
    }

    pub(super) fn managed_request<'call>(
        &self,
        branch: BranchCall<'call>,
    ) -> Result<ManagedCall<'call>, ExecutionError<Access>> {
        let BranchCall {
            call,
            routed,
            header,
        } = branch;
        let Some(server) = routed.mcp_server.as_ref() else {
            return Err(ExecutionError::server_unavailable(&routed.name));
        };
        Ok(ManagedCall {
            context: CallContext::from_call(call, header),
            server_name: server_name(server, &routed.server_name),
            name: &routed.original_tool_name,
            arguments: call.arguments,
            guardrail_context: call.guardrail_context,
        })
    }

    async fn local_response(&self, request: LocalCall<'_>, wire: WireCompat) -> ToolResult<Access> {
        match self.local.call(request).await {
            Ok(outcome) => Ok(ToolCallResult::Complete(complete_call_tool_result(
                outcome, wire,
            ))),
            Err(LocalToolError::NotFound(name)) => Err(ExecutionError::http(
                404,
                JsonValue::String(format!("Tool '{name}' not found")),
            )),
            Err(LocalToolError::UpstreamAuth(error)) => Err(ExecutionError::UpstreamAuth(error)),
            Err(LocalToolError::Failed(message)) => {
                Ok(ToolCallResult::Complete(local_error_result(&message)))
            }
        }
    }
}

fn prefix_server<'call, Access: StdError + Send + Sync + 'static>(
    call: &'call Call<'_>,
    routed: &'call Routed,
) -> Option<&'call MCPServer> {
    call.allowed_servers
        .iter()
        .find(|server| server.fields.name == routed.server_name)
}

fn required_server<Access: StdError + Send + Sync + 'static>(
    routed: &Routed,
) -> Result<&MCPServer, ExecutionError<Access>> {
    match routed.mcp_server.as_ref() {
        Some(server) => Ok(server),
        None => Err(ExecutionError::server_unavailable(&routed.name)),
    }
}

pub(super) fn managed_error<Access: StdError + Send + Sync + 'static>(
    error: ManagedError,
) -> ExecutionError<Access> {
    match error {
        ManagedError::UpstreamAuth(error) => ExecutionError::UpstreamAuth(error),
        ManagedError::Failed(message) => ExecutionError::internal("MCPError", message),
    }
}

fn local_error_result(message: &str) -> CallToolResult {
    CallToolResult {
        content: vec![ContentBlock::Text(TextContent {
            text: format!("Error: {message}"),
            extra: Object::new(),
        })],
        is_error: true,
        structured_content: None,
        meta: None,
    }
}

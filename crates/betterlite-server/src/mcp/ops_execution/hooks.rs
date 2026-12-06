use std::error::Error as StdError;

use betterlite_mcp::server_record::MCPServer;

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_auth::byok::CredentialRead;
use crate::mcp::ops_execution::error::ExecutionError;
use crate::mcp::ops_execution::execute::Operations;
use crate::mcp::ops_execution::guardrails::PostCallGuardrails;
use crate::mcp::ops_execution::helpers::raw_header_map;
use crate::mcp::ops_execution::local::LocalTools;
use crate::mcp::ops_execution::logging::ToolCallLog;
use crate::mcp::ops_execution::managed::ManagedTools;
use crate::mcp::ops_execution::route::Routing;
use crate::mcp::ops_execution::types::Call;
use crate::mcp::ops_execution::warm_up::ToolWarmUp;
use crate::mcp::tool_precheck::{PreCallCheck, PreCallHookResult, pre_call_check};

pub(super) struct PreCallRequest<'call> {
    pub server: &'call MCPServer,
    pub name: &'call str,
    pub server_name: &'call str,
    pub arguments: &'call ToolArguments,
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
    pub(super) async fn hooked_arguments(
        &self,
        call: &Call<'_>,
        server: &MCPServer,
        name: &str,
        server_name: &str,
    ) -> Result<ToolArguments, ExecutionError<Access>> {
        let hook = self
            .pre_call(
                call,
                PreCallRequest {
                    server,
                    name,
                    server_name,
                    arguments: call.arguments,
                },
            )
            .await?;
        Ok(hook.arguments.unwrap_or_else(|| call.arguments.clone()))
    }

    async fn pre_call(
        &self,
        call: &Call<'_>,
        request: PreCallRequest<'_>,
    ) -> Result<PreCallHookResult, ExecutionError<Access>> {
        let raw = raw_header_map(call.raw_headers);
        pre_call_check(PreCallCheck {
            name: request.name,
            arguments: request.arguments,
            server_name: request.server_name,
            auth: call.auth,
            hooks: self.hooks,
            access: self.access,
            server: request.server,
            prefix_policy: self.routing.policy().clone(),
            raw_headers: &raw,
            header_context: self.header_context,
            logging: self.request_logger,
            guardrail_context: call.guardrail_context,
        })
        .await
        .map_err(ExecutionError::from_precheck)
    }
}

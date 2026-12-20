use std::error::Error as StdError;

use async_trait::async_trait;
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
use crate::mcp::tool_precheck::{PreCallCheck, pre_call_check};

// LiteLLM's pre-call guardrail hooks, which may rewrite a local tool call's arguments
#[async_trait]
pub(super) trait HookDispatch<Access>
where
    Access: StdError + Send + Sync + 'static,
{
    async fn hooked_arguments(
        &self,
        call: &Call<'_>,
        server: &MCPServer,
        name: &str,
        server_name: &str,
    ) -> Result<ToolArguments, ExecutionError<Access>>;
}

#[async_trait]
impl<Route, Managed, Local, Post, Log, Warm, Store, Access> HookDispatch<Access>
    for Operations<'_, Route, Managed, Local, Post, Log, Warm, Store, Access>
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
    async fn hooked_arguments(
        &self,
        call: &Call<'_>,
        server: &MCPServer,
        name: &str,
        server_name: &str,
    ) -> Result<ToolArguments, ExecutionError<Access>> {
        let raw = raw_header_map(call.raw_headers);
        let hook = pre_call_check(PreCallCheck {
            name,
            arguments: call.arguments,
            server_name,
            auth: call.auth,
            hooks: self.hooks,
            access: self.access,
            server,
            prefix_policy: self.routing.policy().clone(),
            raw_headers: &raw,
            header_context: self.header_context,
            logging: self.request_logger,
            guardrail_context: call.guardrail_context,
        })
        .await
        .map_err(ExecutionError::from_precheck)?;
        Ok(hook.arguments.unwrap_or_else(|| call.arguments.clone()))
    }
}

use super::{GuardrailLogWriter, MCPServer, McpLlmTools, hooks, listing::raw, logging::Result};
use crate::app::inference::failure_logging::{FailureExit, HookStep, hook_step};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use async_trait::async_trait;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::responses_mcp_execute::{
    McpToolExecution,
    error::ExecuteError,
    logging::LogRequest,
    records::{CallContext, ToolRequest},
};
use betterlite_mcp::{
    client::tools::result::{CallToolResult, ToolCallResult},
    registry::{lookup::ServerLookups as _, tool_owner::ToolOwnerLookups as _},
};
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    ops_execution::{
        calls::CallContext as Credentials,
        managed::{ManagedCall, ManagedError},
    },
    ops_scoping::tools::resolve_display_name,
    tool_precheck::records::RequestLogger,
};
use std::sync::{Arc, Mutex, PoisonError};
use std::{error::Error, io, slice::from_ref};

pub(super) fn transport<E>(error: E) -> ExecuteError
where
    E: Error + Send + Sync + 'static,
{
    tracing::warn!(%error, "Gateway MCP call failed");
    ExecuteError::Transport {
        source: io::Error::other(error),
    }
}
#[async_trait]
impl<A> McpToolExecution for McpLlmTools<A> {
    async fn get_mcp_server_by_name(&self, name: &str) -> Result<Option<MCPServer>> {
        let area = (self.lookup_area)().map_err(transport)?;
        let registry = area.core.registry.servers.read().await;
        Ok(registry.server_by_name(name, None).cloned())
    }
    async fn get_server_from_tool_name(&self, name: &str) -> Result<Option<MCPServer>> {
        let area = (self.lookup_area)().map_err(transport)?;
        let registry = &area.core.registry;
        let servers = registry.servers.read().await;
        let lock = registry.owners.read();
        let owners = lock.unwrap_or_else(PoisonError::into_inner);
        Ok(servers
            .server_for_tool_name(name, &owners, &registry.prefixes, &area.core.payload.stdio)
            .cloned())
    }
    async fn resolve_display_name(&self, name: &str, server: &MCPServer) -> Result<String> {
        let area = (self.lookup_area)().map_err(transport)?;
        let prefixes = &area.core.registry.prefixes;
        Ok(resolve_display_name(name, from_ref(server), prefixes))
    }
    async fn call_tool(&self, call: &ToolRequest<'_>) -> Result<CallToolResult> {
        let guard = convert(&call.context.guardrail_context).map_err(transport)?;
        let services = self.services().map_err(transport)?;
        let request = ManagedCall {
            server_name: call.server_name,
            name: call.name,
            arguments: &call.arguments.clone().into_iter().collect(),
            guardrail_context: Some(&guard),
            context: Credentials {
                auth: self.key.as_deref(),
                mcp_auth_header: call.headers.auth_header.clone(),
                server_auth_headers: call.headers.server_auth_headers.as_ref(),
                oauth2_headers: call.headers.oauth2_headers.as_ref(),
                raw_headers: &raw(call.headers.raw_headers.as_ref()),
                client_ip: None,
                root_path: &services.upstream.clients.settings.scalar_root_path,
            },
        };
        let logger = call
            .logger
            .map(|_| -> Arc<dyn RequestLogger> { Arc::<GuardrailLogWriter>::clone(&self.writer) });
        match services.model_call(request, logger).await {
            Ok(ToolCallResult::Complete(result)) => Ok(result),
            Ok(ToolCallResult::InputRequired(_)) => Err(transport(io::Error::other(
                "MCP tool requires interactive input",
            ))),
            Err(ManagedError::Dispatch(source)) => {
                Err(hooks::dispatch_error(*source, &self.rejection))
            }
            Err(ManagedError::UpstreamAuth(source)) => Err(ExecuteError::Http {
                status: source.status_code,
            }),
            Err(error @ ManagedError::Failed(_)) => Err(transport(error)),
        }
    }
    async fn post_mcp_call_hook(
        &self,
        data: &RequestData,
        _context: &CallContext,
        response: CallToolResult,
    ) -> Result<CallToolResult> {
        let services = self.services().map_err(transport)?;
        services
            .model_post_call(response, data, self.key.as_deref(), self.writer.as_ref())
            .await
            .map_err(|error| hooks::capture(error, &self.rejection))
    }
    async fn post_call_failure_hook(
        &self,
        call: &LogRequest,
        _context: &CallContext,
        failure: &ExecuteError,
        _traceback_limit: i64,
    ) -> Result<()> {
        let slot = self.rejection.lock();
        let original = slot.unwrap_or_else(PoisonError::into_inner).take();
        let error = original.unwrap_or_else(|| callback_error(failure));
        let input = HookStep {
            data: &convert(&call.data).map_err(hooks::rejected)?,
            error: &error,
            key: self.key.as_deref().ok_or(ExecuteError::Logging)?,
            route: Some(call.route),
        };
        let services = self.services().map_err(transport)?;
        let pending = self.pending.lock();
        let log = pending.unwrap_or_else(PoisonError::into_inner).take();
        let exit = FailureExit::for_server(&services.state).map_err(transport)?;
        let logging = log.map(|state| exit.logging(&Arc::new(Mutex::new(state))));
        let _answer = hook_step(&services.hooks.logging, input, logging).await;
        Ok(())
    }
}
fn callback_error(failure: &ExecuteError) -> ProxyHookError {
    let http = |status| ProxyHookError::Http {
        status,
        detail: failure.to_string(),
    };
    match failure {
        ExecuteError::Http { status } => http(*status),
        ExecuteError::Timeout { .. } => http(504),
        ExecuteError::ArgumentType => http(400),
        ExecuteError::UnofferedTool
        | ExecuteError::Pii { .. }
        | ExecuteError::Guardrail { .. }
        | ExecuteError::Metadata { .. }
        | ExecuteError::Principal(_)
        | ExecuteError::Limit(_)
        | ExecuteError::Selection(_)
        | ExecuteError::Transport { .. }
        | ExecuteError::Logging => ProxyHookError::Other(failure.to_string()),
    }
}

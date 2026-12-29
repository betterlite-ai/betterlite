use super::{McpLlmTools, Ports, hooks, listing::raw, logging};

use crate::app::inference::failure_logging::{FailureExit, HookStep, hook_step};
use crate::mcp_proxy_hooks::ProxyLoggingHooks;
use async_trait::async_trait;
use betterlite_core::api::{
    request_destination::RequestData,
    responses_mcp_execute::{
        McpToolExecution,
        error::ExecuteError,
        logging::{ExecutionLog, LogRequest, ToolLog},
        records::{CallContext, ToolRequest},
    },
};
use betterlite_mcp::{
    client::tools::result::{CallToolResult, ToolCallResult},
    outbound_credentials::collaborators::OAuthTokenStore as _,
    registry::{lookup::ServerLookups as _, tool_owner::ToolOwnerLookups as _},
    server_record::MCPServer,
    wire_compat::tool_outcome::WireCompat,
};
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::HeaderSanitizeContext,
    ops_execution::guardrails::PostCallGuardrails as _,
    ops_scoping::tools::resolve_display_name,
    tool_call::{ToolCall, credentials::OAuthRead},
    tool_precheck::records::{GuardrailLogWriter, RequestLogger},
};
use chrono::{DateTime, Utc};
use std::sync::{Arc, Mutex, PoisonError};
use std::{error::Error, io};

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
impl<A: Send + Sync> ExecutionLog for McpLlmTools<A> {
    fn now(&self) -> DateTime<Utc> {
        (self.now)()
    }
    fn new_call_id(&self) -> String {
        (self.id)().to_string()
    }
    async fn initialize(
        &self,
        request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        let active = logging::initialize(self, request)?;
        Ok(Some(Box::new(active)))
    }
}
#[async_trait]
impl<A: Send + Sync> McpToolExecution for McpLlmTools<A> {
    async fn get_mcp_server_by_name(&self, name: &str) -> Result<Option<MCPServer>, ExecuteError> {
        let area = self.area().map_err(transport)?;
        let registry = area.core.registry.servers.read().await;
        Ok(registry.server_by_name(name, None).cloned())
    }
    async fn get_server_from_tool_name(
        &self,
        name: &str,
    ) -> Result<Option<MCPServer>, ExecuteError> {
        let area = self.area().map_err(transport)?;
        let registry = &area.core.registry;
        let servers = registry.servers.read().await;
        let owners = registry
            .owners
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(servers
            .server_for_tool_name(name, &owners, &registry.prefixes, &area.core.payload.stdio)
            .cloned())
    }
    async fn resolve_display_name(
        &self,
        name: &str,
        server: &MCPServer,
    ) -> Result<String, ExecuteError> {
        let area = self.area().map_err(transport)?;
        Ok(resolve_display_name(
            name,
            std::slice::from_ref(server),
            &area.core.registry.prefixes,
        ))
    }
    async fn call_tool(&self, call: &ToolRequest<'_>) -> Result<CallToolResult, ExecuteError> {
        let guard = convert(&call.context.guardrail_context).map_err(transport)?;
        let scan = HeaderSanitizeContext {
            upstream_credential_names: &self.credential_names(),
            identity_header_names: &self.identity_headers,
            custom_key_header_name: self.key_header.as_deref(),
            client_side_auth_header_name: &self.settings.header_name,
        };
        let services = self.services().map_err(transport)?;
        let request = ToolCall::<Ports> {
            server_name: call.server_name,
            name: call.name,
            arguments: call.arguments.clone().into_iter().collect(),
            auth: self.key.as_deref(),
            mcp_auth_header: call.headers.auth_header.clone(),
            server_auth_headers: call.headers.server_auth_headers.as_ref(),
            oauth2_headers: call.headers.oauth2_headers.as_ref(),
            raw_headers: &raw(call.headers.raw_headers.as_ref()),
            hooks: Some(Arc::<ProxyLoggingHooks>::clone(&services.hooks)),
            logging: call.logger.map(|_| -> Arc<dyn RequestLogger> {
                Arc::<GuardrailLogWriter>::clone(&self.writer)
            }),
            guardrail_context: Some(&guard),
            header_context: &scan,
            client_ip: None,
            root_path: &services.upstream.clients.settings.scalar_root_path,
            progress: None,
            cancelled: services.mcp.core.health_sources.cancel.child_token(),
            wire_compat: WireCompat::Legacy,
        };
        dispatch(&services, request).await
    }
    async fn post_mcp_call_hook(
        &self,
        data: &RequestData,
        _context: &CallContext,
        response: CallToolResult,
    ) -> Result<CallToolResult, ExecuteError> {
        let services = self.services().map_err(transport)?;
        (&services)
            .post_mcp_call(response, data, self.key.as_deref())
            .await
            .map_err(hooks::rejected)
    }
    async fn post_call_failure_hook(
        &self,
        call: &LogRequest,
        _context: &CallContext,
        failure: &ExecuteError,
        _traceback_limit: i64,
    ) -> Result<(), ExecuteError> {
        let input = HookStep {
            data: &convert(&call.data).map_err(hooks::rejected)?,
            error: &hooks::failure_hook(failure),
            key: self.key.as_deref().ok_or(ExecuteError::Logging)?,
            route: Some(call.route),
        };
        let services = self.services().map_err(transport)?;
        let log = {
            let pending = self.pending.lock();
            pending.unwrap_or_else(PoisonError::into_inner).take()
        };
        let exit = FailureExit::for_server(&services.state).map_err(transport)?;
        let logging = log.map(|state| exit.logging(&Arc::new(Mutex::new(state))));
        let _answer = hook_step(&services.hooks.logging, input, logging).await;
        Ok(())
    }
}

async fn dispatch(
    ports: &Ports,
    request: ToolCall<'_, Ports>,
) -> Result<CallToolResult, ExecuteError> {
    let tokens = Arc::clone(&ports.mcp.tokens.caches.oauth);
    let oauth: Box<OAuthRead> = Box::new(move |server, user| {
        let cache = Arc::clone(&tokens);
        Box::pin(async move {
            let stored = cache
                .fetch(user, &server.fields.server_id)
                .await
                .inspect_err(|error| tracing::warn!(%error, "MCP OAuth unavailable"));
            Ok(stored.ok().flatten().map(|token| token.access_token))
        })
    });
    let outcome = ports
        .model_call(request, oauth.as_ref())
        .await
        .map_err(hooks::dispatch_error)?;
    match outcome {
        ToolCallResult::Complete(result) => Ok(result),
        ToolCallResult::InputRequired(_) => Err(transport(io::Error::other(
            "MCP tool requires interactive input",
        ))),
    }
}

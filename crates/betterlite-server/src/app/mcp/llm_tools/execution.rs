use super::{
    McpLlmTools, hooks,
    listing::{byok, raw, rows},
};
use crate::app::mcp::{identity::access::registry::snapshot, state::McpState};
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp_proxy_hooks::ProxyLoggingHooks;
use crate::proxy_logging::state::{FailureCall, route_hooks::post_call_failure_hook};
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
    client::tools::{
        progress::ProgressHost,
        result::{CallToolResult, ToolCallResult},
    },
    outbound_credentials::collaborators::OAuthTokenStore as _,
    registry::{lookup::ServerLookups as _, tool_owner::ToolOwnerLookups as _},
    request_context::McpContext,
    server_record::MCPServer,
    wire_compat::tool_outcome::WireCompat,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::HeaderSanitizeContext,
    ops_auth::byok::DatabaseRead,
    ops_scoping::tools::resolve_display_name,
    tool_call::{ToolCall, ToolCalls, credentials::OAuthRead, limits::CallLimits, resolve::Lookup},
};
use chrono::{DateTime, Utc};
use std::sync::{Arc, PoisonError};
use std::{convert::Infallible, fmt::Display, io};
use uuid::Uuid;

fn transport<E: Display>(error: E) -> ExecuteError {
    let source = io::Error::other(error.to_string());
    tracing::warn!(%source, "Gateway MCP call failed");
    ExecuteError::Transport { source }
}
pub(super) struct Progress;
impl ProgressHost for Progress {
    type Error = Infallible;
    async fn report(&self, progress: f64, total: Option<f64>) -> Result<(), Infallible> {
        tracing::debug!(progress, ?total, "MCP tool progress");
        Ok(())
    }
}
#[async_trait]
impl<A: Send + Sync> ExecutionLog for McpLlmTools<A> {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
    fn new_call_id(&self) -> String {
        Uuid::new_v4().to_string()
    }
    async fn initialize(
        &self,
        request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        tracing::debug!(route=request.route,started=?request.start,"MCP tool execution");
        Ok(None)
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
        let area = self.area().map_err(transport)?;
        let upstream = area.upstream.as_ref().map_err(transport)?;
        let registry = &area.core.registry;
        let servers = snapshot(registry).await;
        let live = &registry.owners;
        let owners = live.read().unwrap_or_else(PoisonError::into_inner).clone();
        let lookup = Lookup {
            registry: &servers,
            owners: &owners,
            policy: &registry.prefixes,
            stdio: &area.core.payload.stdio,
        };
        let guard = convert(&call.context.guardrail_context).map_err(transport)?;
        let scan = HeaderSanitizeContext {
            upstream_credential_names: &self.credential_names(servers.get_registry()),
            identity_header_names: &self.identity_headers,
            custom_key_header_name: self.key_header.as_deref(),
            client_side_auth_header_name: &self.settings.header_name,
        };
        let request = ToolCall::<Progress> {
            server_name: call.server_name,
            name: call.name,
            arguments: call.arguments.clone().into_iter().collect(),
            auth: self.key.as_deref(),
            mcp_auth_header: call.headers.auth_header.clone(),
            server_auth_headers: call.headers.server_auth_headers.as_ref(),
            oauth2_headers: call.headers.oauth2_headers.as_ref(),
            raw_headers: &raw(call.headers.raw_headers.as_ref()),
            hooks: Some(Arc::<ProxyLoggingHooks>::clone(&self.hooks)),
            logging: None,
            guardrail_context: Some(&guard),
            header_context: &scan,
            client_ip: None,
            root_path: &upstream.clients.settings.scalar_root_path,
            progress: None,
            cancelled: area.core.health_sources.cancel.child_token(),
            wire_compat: WireCompat::Legacy,
        };
        dispatch(self, &area, lookup, request).await
    }
    async fn post_mcp_call_hook(
        &self,
        data: &RequestData,
        _context: &CallContext,
        response: CallToolResult,
    ) -> Result<CallToolResult, ExecuteError> {
        hooks::guard(self, data, response).await
    }
    async fn post_call_failure_hook(
        &self,
        call: &LogRequest,
        context: &CallContext,
        failure: &ExecuteError,
        _traceback_limit: i64,
    ) -> Result<(), ExecuteError> {
        let auth = self.key.as_deref().ok_or(ExecuteError::Logging)?;
        let mut data: JsonMap = convert(&call.data).map_err(hooks::rejected)?;
        let key = FailureKey {
            request_route: Some(call.route.to_owned()),
            team_id: context.principal.team_id.clone(),
            logged_key_metadata: JsonMap::new(),
        };
        let input = FailureCall {
            request_data: &mut data,
            error: &ProxyHookError::Other(failure.to_string()),
            auth,
            key,
            error_type: None,
            route: Some(call.route),
            traceback: None,
            logging: None,
        };
        let _answer = Box::pin(post_call_failure_hook(&self.hooks.logging, input)).await;
        Ok(())
    }
}

async fn dispatch<A: Send + Sync>(
    ports: &McpLlmTools<A>,
    area: &McpState,
    lookup: Lookup<'_>,
    request: ToolCall<'_, Progress>,
) -> Result<CallToolResult, ExecuteError> {
    let upstream = area.upstream.as_ref().map_err(transport)?;
    let registry = &area.core.registry;
    let store = rows(area).map_err(transport)?;
    let db = store.as_ref().map(|rows| DatabaseRead {
        rows,
        cipher: &registry.parts.cipher,
    });
    let tokens = Arc::clone(&area.tokens.caches.oauth);
    let oauth: Box<OAuthRead> = Box::new(move |server, user| {
        let cache = Arc::clone(&tokens);
        Box::pin(async move {
            let stored = cache.fetch(user, &server.fields.server_id).await;
            Ok(stored.ok().flatten().map(|token| token.access_token))
        })
    });
    let calls = ToolCalls {
        lookup,
        clients: &upstream.clients,
        byok: byok(area, db.as_ref(), request.root_path),
        oauth: oauth.as_ref(),
        limits: &CallLimits::default(),
        registry: &registry.tools,
        runtime: Arc::clone(&upstream.runtime),
        instructions: &upstream.listing.instructions,
        tasks: registry.parts.tasks.clone(),
    };
    let outcome = Box::pin(calls.call_tool(request, ports, &mut McpContext::default()))
        .await
        .map_err(transport)?;
    match outcome {
        ToolCallResult::Complete(result) => Ok(result),
        ToolCallResult::InputRequired(_) => Err(transport("MCP tool requires interactive input")),
    }
}

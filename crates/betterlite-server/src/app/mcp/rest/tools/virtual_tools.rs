mod tests;
pub(super) use super::direct::gateway_context;
use super::{Ports, direct::Details};
use crate::api::mcp_rest_tool_execution::ports::{CallLog, ToolCallLogs as _};
use crate::proxy_logging::failure_ports::{factory::StateLoggingFactory, runtime::failure_runtime};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::updates::update_environment_variables;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::ToolOutcome;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::function_setup::environment::setup_environment;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::hook_payloads::GuardrailContext;
use betterlite_server_mcp::mcp::ops_execution::error::{ExecutionError, USER_NOT_ALLOWED};
use betterlite_server_mcp::mcp::ops_execution::logging::{CallRecord, LogError, ToolCallLog};
use betterlite_server_mcp::mcp::ops_execution::types::{CallFailure, RequestData};
use betterlite_server_mcp::mcp::ops_execution::virtual_dispatch::{
    VirtualLogging, VirtualLoggingRequest, VirtualProxyCall, VirtualToolCall, VirtualTools,
};
use betterlite_server_mcp::mcp::ops_gateway::backend::{
    EnrichCall, ExecuteCall, GatewayBackend, ListingCall, RequestCredentials, ScopedCall,
    context_headers,
};
use betterlite_server_mcp::mcp::ops_gateway::context::OperationContext;
use betterlite_server_mcp::mcp::ops_gateway::error::{GatewayError, http_detail_message};
use betterlite_server_mcp::mcp::search_handlers::error::SearchHandlerError;
use betterlite_server_mcp::mcp::search_handlers::ports::{
    McpDenial, McpOperations, SearchPortError as Error, ToolExecution,
};
use betterlite_server_mcp::mcp::search_handlers::types::{
    AgentSearchRequest, CallerScope, HandlerContext, McpRequestScope, McpToolSearchRequest,
    ProxyToolRequest, SkillSearchRequest, ToolCallRequest,
};
use betterlite_server_mcp::mcp::search_handlers::{
    handle_agent_search, handle_mcp_proxy_tool, handle_mcp_tool_call, handle_mcp_tool_search,
    handle_skill_search,
};
use betterlite_server_mcp::mcp::tool_search::MCP_PROXY_CALL_TOOL_NAME;
use chrono::{DateTime, FixedOffset, Utc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fmt::Display, future::ready, sync::Arc};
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

// The /mcp/proxy call_tool log is shared with the nested call, and a typed upstream challenge skips the failure hook.
pub(super) struct Proxy {
    log: Box<dyn CallLog>,
    challenged: AtomicBool,
}
struct Handle(Arc<Proxy>);
type Time = DateTime<FixedOffset>;
#[async_trait]
impl ToolCallLog for Handle {
    fn suppress_completed_success(&self) {
        self.0.log.logging().suppress_completed_success();
    }
    async fn post_mcp_tool_call_hook(
        &self,
        result: CallToolResult,
        start: Time,
        end: Time,
    ) -> Result<CallToolResult, LogError> {
        let log = self.0.log.logging();
        log.post_mcp_tool_call_hook(result, start, end).await
    }
    async fn record(&self, record: CallRecord<'_>, start: Time, end: Time) -> Result<(), LogError> {
        self.0.log.logging().record(record, start, end).await
    }
    async fn post_call_failure(
        &self,
        failure: &CallFailure,
        data: &RequestData,
        auth: &UserAPIKeyAuth,
        route: &str,
    ) -> Result<(), LogError> {
        if self.0.challenged.load(Ordering::Acquire) {
            return Ok(());
        }
        let log = self.0.log.logging();
        log.post_call_failure(failure, data, auth, route).await
    }
}

#[derive(Default)]
pub(super) struct Resolved {
    servers: OnceCell<Vec<MCPServer>>,
    log: OnceCell<Arc<Proxy>>,
}

pub(super) trait WithPorts: GatewayBackend {
    fn ports(&self) -> Option<&Ports>;
}
impl WithPorts for Ports {
    fn ports(&self) -> Option<&Ports> {
        Some(self)
    }
}

fn failed(error: &dyn Display) -> GatewayError {
    GatewayError::Other {
        error_type: "MCPError".to_owned(),
        message: error.to_string(),
    }
}

#[async_trait]
impl VirtualLogging for Gateway<'_> {
    type Error = GatewayError;
    async fn build(
        &self,
        request: VirtualLoggingRequest<'_>,
    ) -> Result<Box<dyn ToolCallLog>, Self::Error> {
        let proxy_call = self.context.mcp_proxy_mode && request.name == MCP_PROXY_CALL_TOOL_NAME;
        let Some(ports) = self.backend.ports().filter(|_| proxy_call) else {
            return Ok(Box::new(Details::from(&self.data)));
        };
        let arguments = Json::Object(request.arguments.clone());
        let enrich = EnrichCall {
            body: RequestData::from([
                ("name".to_owned(), Json::Text(request.name.to_owned())),
                ("arguments".to_owned(), arguments),
            ]),
            auth: request.auth,
            raw_headers: request.raw_headers,
            client_ip: request.client_ip,
        };
        let data = self.backend.enrich_logging(enrich).await?;
        let runtime = Arc::new(failure_runtime(&ports.state).map_err(|error| failed(&error))?);
        let payload = convert(&data).map_err(|error| failed(&error))?;
        let id = (ports.call_id)().to_string();
        let factory = StateLoggingFactory { runtime };
        let logging = factory.logging_state("call_mcp_tool", &id, &payload);
        let mut state = logging.map_err(|error| failed(&error))?;
        state.start_time = Utc::now().fixed_offset();
        let environment = setup_environment(state.model.clone(), &data);
        let update = environment.update;
        update_environment_variables(&mut state, &environment.litellm_params, update)
            .map_err(|error| failed(&error))?;
        state.model_call_details.extend(data.clone());
        let log = ports.call_log(state, &data);
        let proxy = Arc::new(Proxy {
            log,
            challenged: AtomicBool::new(false),
        });
        let resolved = self.servers.get_or_init(|| ready(Resolved::default()));
        let _stored = resolved.await.log.set(Arc::clone(&proxy));
        Ok(Box::new(Handle(proxy)))
    }
}

pub(super) struct Gateway<'call> {
    pub root: &'call str,
    pub log: Option<&'call dyn ToolCallLog>,
    pub backend: &'call dyn WithPorts,
    pub context: OperationContext,
    pub servers: OnceCell<Resolved>,
    pub data: RequestData,
}

fn port_error(error: GatewayError) -> Error {
    let detail = if let GatewayError::Http { detail, .. } = &error {
        http_detail_message(detail)
    } else {
        error.to_string()
    };
    Error {
        detail,
        gateway: Some(Box::new(error)),
    }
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
        let listing = self.backend.list_at_root(call, self.root).await;
        Ok(listing.map_err(port_error)?.tools)
    }
    async fn get_allowed_mcp_servers(
        &self,
        _caller: &CallerScope,
        _scope: &McpRequestScope,
    ) -> Result<Vec<String>, Error> {
        let call = ScopedCall::from_context(&self.context);
        let resolved = self.servers.get_or_init(|| ready(Resolved::default()));
        let allowed = resolved
            .await
            .servers
            .get_or_try_init(|| self.backend.request_scope(call))
            .await
            .map_err(port_error)?;
        let ids = allowed.iter().map(|server| server.fields.server_id.clone());
        Ok(ids.collect())
    }
    async fn raise_denied_scoped_mcp_access(
        &self,
        _caller: &CallerScope,
        _scope: &McpRequestScope,
        requested_names: &[String],
    ) -> McpDenial {
        let call = ScopedCall {
            names: Some(requested_names),
            ..ScopedCall::from_context(&self.context)
        };
        let detail = port_error(self.backend.denial(call).await).detail;
        McpDenial { detail }
    }
    async fn execute_mcp_tool(&self, call: ToolExecution<'_>) -> Result<ToolOutcome, Error> {
        let resolved = self.servers.get();
        let servers = resolved.and_then(|found| found.servers.get());
        let allowed = servers.map(Vec::as_slice).unwrap_or_default();
        let ids = allowed.iter().map(|server| &server.fields.server_id);
        if allowed.is_empty() || !ids.eq(call.allowed_servers) {
            return Err(Error {
                gateway: None,
                detail: USER_NOT_ALLOWED.to_owned(),
            });
        }
        let arguments = convert(call.arguments).map_err(|error| Error {
            gateway: None,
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
        let proxy = resolved.and_then(|found| found.log.get());
        let log = self
            .log
            .or_else(|| proxy.map(|shared| shared.log.logging()));
        match self.backend.execute_with_log(request, self.root, log).await {
            Ok(ToolCallResult::Complete(result)) => Ok(ToolOutcome::Complete(result)),
            Ok(ToolCallResult::InputRequired(result)) => Ok(ToolOutcome::InputRequired(result)),
            Err(error) => Err(execution_error(error, proxy.map(Arc::as_ref))),
        }
    }
}

fn execution_error(error: GatewayError, proxy: Option<&Proxy>) -> Error {
    let challenge = matches!(&error, GatewayError::UpstreamAuth(_))
        || matches!(&error, GatewayError::Execution(cause) if matches!(cause.as_ref(), ExecutionError::UpstreamAuth(_)));
    let _was = proxy.map(|seen| seen.challenged.fetch_or(challenge, Ordering::Release));
    port_error(error)
}

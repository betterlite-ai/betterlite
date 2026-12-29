mod tests;
use super::{
    Ports, call,
    catalog::WarmUp,
    execution::{Local, Managed, Progress, byok},
    guard::{CallHooks, Post},
    logs::callback_data,
    tokens::{Database, rows},
};
use crate::api::mcp_rest_tool_execution::failure::ToolCallFailure;
use crate::app::mcp::identity::access::registry::snapshot;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::registry::tool_owner::{ToolOwnerLookups as _, server_exposes_tool};
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::env_vars::MCPMissingUserEnvVarsError;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, iter_known_server_prefixes};
use betterlite_models::decisions::Json;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_mcp::mcp::catalog_guard::headers::HeaderSanitizeContext;
use betterlite_server_mcp::mcp::ops_execution::call::CallToolRequest;
use betterlite_server_mcp::mcp::ops_execution::error::{ExecutionError, InternalError};
use betterlite_server_mcp::mcp::ops_execution::execute::Operations;
use betterlite_server_mcp::mcp::ops_execution::logging::{CallRecord, LogError, ToolCallLog};
use betterlite_server_mcp::mcp::ops_execution::route::Routing;
use betterlite_server_mcp::mcp::ops_execution::types::{
    Call, CallFailure, RequestData, StandardLoggingMcpToolCall,
};
use betterlite_server_mcp::mcp::ops_gateway::error::GatewayError;
use betterlite_server_mcp::mcp::ops_gateway::operation::ProgressSink;
use betterlite_server_mcp::mcp::tool_call::error::CallError;
use betterlite_server_mcp::mcp::upstream_client::environment::EnvError;
use chrono::{DateTime, FixedOffset};
use std::{
    mem::take,
    sync::{Arc, Mutex, PoisonError},
};
use tokio::sync::OnceCell;

impl From<&ExecutionError<RestAccessError>> for ToolCallFailure {
    fn from(error: &ExecutionError<RestAccessError>) -> Self {
        match error {
            ExecutionError::UpstreamAuth(challenge) => Self::UpstreamAuth(challenge.clone()),
            ExecutionError::Guardrail(hook) => Self::from(hook.clone()),
            ExecutionError::Cancelled => Self::from_log(LogError::Cancelled),
            ExecutionError::Log(log) => Self::from_log(log.clone()),
            ExecutionError::Access(access) => Self::from_access(access.clone()),
            ExecutionError::Internal { error_type, source } => {
                if let InternalError::Call(call) = source
                    && let CallError::Environment(EnvError::Missing(missing)) = call.as_ref()
                {
                    return Self::missing_user_env_vars(MCPMissingUserEnvVarsError {
                        server_id: missing.server_id.clone(),
                        server_name: missing.server_name.clone(),
                        missing: missing.missing.clone(),
                        setup_url: missing.setup_url.clone(),
                    });
                }
                if let InternalError::Serialization(json) = source {
                    return Self::Serialization(Arc::clone(json));
                }
                Self::Internal {
                    error_type: error_type.clone(),
                    message: source.to_string(),
                }
            }
            failure @ (ExecutionError::Http { .. } | ExecutionError::PreCheck(_)) => {
                match failure.http_response() {
                    Some(response) => Self::Http {
                        status: response.status,
                        detail: response.detail,
                        headers: response.headers.into_iter().collect(),
                    },
                    None => call::failure(failure),
                }
            }
        }
    }
}

// Only transport calls turn these failures into MCP tool results. REST needs the original headers.
pub(super) fn tool_failure(error: ExecutionError<RestAccessError>) -> GatewayError {
    match error {
        ExecutionError::Guardrail(hook) | ExecutionError::Log(LogError::Guardrail(hook)) => {
            let ProxyHookError::Http { status, .. } = hook else {
                return GatewayError::Guardrail(hook);
            };
            http_failure(status, ToolCallFailure::from(hook))
        }
        ExecutionError::Http { response, .. } => GatewayError::Http {
            status: response.status,
            detail: response.detail,
        },
        ExecutionError::Access(access @ RestAccessError::Http { status, .. }) => {
            http_failure(status, ToolCallFailure::from_access(access))
        }
        ExecutionError::PreCheck(_) => error.http_response().map_or_else(
            || GatewayError::from(error),
            |response| GatewayError::Http {
                status: response.status,
                detail: response.detail,
            },
        ),
        ExecutionError::Internal { error_type, source } => {
            if let InternalError::Call(call) = &source
                && let CallError::Environment(EnvError::Missing(details)) = call.as_ref()
            {
                return GatewayError::Other {
                    error_type: "MCPMissingUserEnvVarsError".to_owned(),
                    message: details.to_string(),
                };
            }
            GatewayError::from(ExecutionError::Internal { error_type, source })
        }
        ExecutionError::UpstreamAuth(_)
        | ExecutionError::Access(RestAccessError::Port(_))
        | ExecutionError::Cancelled
        | ExecutionError::Log(_) => GatewayError::from(error),
    }
}

fn http_failure(status: u16, failure: ToolCallFailure) -> GatewayError {
    let detail = if let ToolCallFailure::Http { detail, .. } = failure {
        detail
    } else {
        JsonValue::Null
    };
    GatewayError::Http { status, detail }
}

// B4728 logs the final result. Execution adds server and cost metadata for the post-call guardrails.
type Log<'call> = Option<&'call dyn ToolCallLog>;
pub(super) struct Details<'log>(Mutex<RequestData>, OnceCell<RequestData>, Log<'log>);
impl From<&RequestData> for Details<'_> {
    fn from(data: &RequestData) -> Self {
        Self(Mutex::new(callback_data(data)), OnceCell::new(), None)
    }
}
type Time = DateTime<FixedOffset>;
#[async_trait]
impl ToolCallLog for Details<'_> {
    fn set_tool_metadata(&self, metadata: &StandardLoggingMcpToolCall, model: &str) {
        if let Some(log) = self.2 {
            log.set_tool_metadata(metadata, model);
        }
        let mut data = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        data.insert("model".to_owned(), Json::Text(model.to_owned()));
        if let Ok(value) = convert(metadata) {
            data.insert("mcp_tool_call_metadata".to_owned(), value);
        }
    }
    fn call_details(&self) -> Option<&RequestData> {
        let mut data = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if self.1.get().is_none() {
            let _stored = self.1.set(take(&mut *data));
        }
        self.1.get()
    }
    fn suppress_completed_success(&self) {
        if let Some(log) = self.2 {
            log.suppress_completed_success();
        }
    }
    async fn post_mcp_tool_call_hook(
        &self,
        result: CallToolResult,
        start: Time,
        end: Time,
    ) -> Result<CallToolResult, LogError> {
        match self.2 {
            Some(log) => log.post_mcp_tool_call_hook(result, start, end).await,
            None => Ok(result),
        }
    }
    async fn record(&self, record: CallRecord<'_>, start: Time, end: Time) -> Result<(), LogError> {
        if let Some(log) = self.2 {
            log.record(record, start, end).await?;
        }
        Ok(())
    }
    async fn post_call_failure(
        &self,
        failure: &CallFailure,
        data: &RequestData,
        auth: &UserAPIKeyAuth,
        route: &str,
    ) -> Result<(), LogError> {
        if let Some(log) = self.2 {
            log.post_call_failure(failure, data, auth, route).await?;
        }
        Ok(())
    }
}
pub(super) async fn routing(ports: &Ports) -> (ServerRegistry, ToolOwners) {
    let live = &ports.mcp.core.registry;
    let servers = snapshot(live).await;
    let owners = live.owners.read().unwrap_or_else(PoisonError::into_inner);
    (servers, owners.clone())
}
type Reply = Result<ToolCallResult, ExecutionError<RestAccessError>>;

pub(super) enum Invocation<'call> {
    Direct(Call<'call>),
    Logged(CallToolRequest<'call>),
}
pub(super) async fn execute(
    ports: &Ports,
    input: Invocation<'_>,
    log: Log<'_>,
    progress: Option<&dyn ProgressSink>,
) -> Reply {
    let (request_data, root_path, client_ip) = match &input {
        Invocation::Direct(call) => (call.request_data, call.root_path, call.client_ip),
        Invocation::Logged(call) => (call.request_data, call.root_path, call.client_ip),
    };
    let registry = &ports.mcp.core.registry;
    let mut details = Details::from(request_data);
    details.2 = log;
    let store = rows(ports).map_err(ExecutionError::Access)?;
    let cipher = &registry.parts.cipher;
    let db = store.as_ref().map(|rows| Database { rows, cipher });
    let scan = ports.scan().await;
    let hooks = &Arc::new(CallHooks {
        proxy: Arc::clone(&ports.hooks),
        logger: log.and_then(ToolCallLog::request_logger),
    });
    let servers = snapshot(registry).await;
    let failure = OnceCell::new();
    let sink = progress.map(Progress);
    let ops = Operations {
        routing: LiveRoute { ports, servers },
        managed: Managed { ports, hooks, sink },
        local: Local { ports, failure },
        warm_up: WarmUp(ports, root_path, client_ip),
        post: Post(ports, hooks.logger.as_deref()),
        log: details,
        byok: byok(ports, db.as_ref(), root_path),
        access: ports,
        hooks: Some(hooks.as_ref()),
        request_logger: hooks.logger.as_deref(),
        header_context: &HeaderSanitizeContext::from(&scan),
    };
    let result = match input {
        Invocation::Direct(call) => Box::pin(ops.execute_mcp_tool(call)).await,
        Invocation::Logged(call) => Box::pin(ops.call_mcp_tool(call)).await,
    };
    let saved = ops.local.failure.into_inner();
    result.map_err(|error| saved.unwrap_or(error))
}

// Keep the server snapshot stable while a warm-up publishes newly learned tool names.
struct LiveRoute<'request> {
    ports: &'request Ports,
    servers: ServerRegistry,
}
impl Routing for LiveRoute<'_> {
    fn policy(&self) -> &PrefixPolicy {
        &self.ports.mcp.core.registry.prefixes
    }
    fn registry_servers(&self) -> Vec<&MCPServer> {
        self.servers.get_registry()
    }
    fn prefixes_of(&self, server: &MCPServer) -> Vec<String> {
        iter_known_server_prefixes(server, self.policy())
    }
    fn server_for_tool_name(&self, name: &str) -> Option<MCPServer> {
        let core = &self.ports.mcp.core;
        let shared = &core.registry.owners;
        let owners = shared.read().unwrap_or_else(PoisonError::into_inner);
        self.servers
            .server_for_tool_name(name, &owners, self.policy(), &core.payload.stdio)
            .cloned()
    }
    fn server_owning_prefix(&self, name: &str) -> Option<MCPServer> {
        self.servers
            .server_owning_prefix(name, self.policy())
            .cloned()
    }
    fn exposes_tool(&self, server: &MCPServer, tool_name: &str) -> bool {
        let shared = &self.ports.mcp.core.registry.owners;
        let owners = shared.read().unwrap_or_else(PoisonError::into_inner);
        server_exposes_tool(server, tool_name, &owners, self.policy())
    }
}

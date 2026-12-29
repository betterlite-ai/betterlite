mod tests;
use super::{
    Ports, call,
    catalog::WarmUp,
    execution::{Local, Managed, byok},
    guard::{CallHooks, Post},
    logs::callback_data,
    tokens::{Database, rows},
};
use crate::api::mcp_rest_tool_execution::failure::ToolCallFailure;
use crate::app::mcp::identity::access::registry::snapshot;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::registry::tool_owner::{ToolOwnerLookups as _, server_exposes_tool};
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::env_vars::MCPMissingUserEnvVarsError;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, iter_known_server_prefixes};
use betterlite_models::decisions::Json;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::catalog_guard::headers::HeaderSanitizeContext;
use betterlite_server_mcp::mcp::ops_execution::call::CallToolRequest;
use betterlite_server_mcp::mcp::ops_execution::error::{ExecutionError, InternalError};
use betterlite_server_mcp::mcp::ops_execution::execute::Operations;
use betterlite_server_mcp::mcp::ops_execution::logging::{LogError, ToolCallLog};
use betterlite_server_mcp::mcp::ops_execution::route::Routing;
use betterlite_server_mcp::mcp::ops_execution::types::{
    Call, RequestData, StandardLoggingMcpToolCall,
};
use betterlite_server_mcp::mcp::tool_call::error::CallError;
use betterlite_server_mcp::mcp::upstream_client::environment::EnvError;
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

// B4728 logs the final result. Execution adds server and cost metadata for the post-call guardrails.
pub(super) struct Details<'log>(
    Mutex<RequestData>,
    OnceCell<RequestData>,
    Option<&'log dyn ToolCallLog>,
);
impl From<&RequestData> for Details<'_> {
    fn from(data: &RequestData) -> Self {
        Self(Mutex::new(callback_data(data)), OnceCell::new(), None)
    }
}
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
    log: Option<&dyn ToolCallLog>,
) -> Reply {
    let (request_data, warm_up) = warmup_context(ports, &input);
    let root_path = warm_up.root;
    let registry = &ports.mcp.core.registry;
    let logger = log.and_then(ToolCallLog::request_logger);
    let mut details = Details::from(request_data);
    details.2 = log;
    let store = rows(ports).map_err(ExecutionError::Access)?;
    let cipher = &registry.parts.cipher;
    let db = store.as_ref().map(|rows| Database { rows, cipher });
    let scan = ports.scan().await;
    let hooks = CallHooks(Arc::clone(&ports.hooks), logger.as_ref().map(Arc::clone));
    let ops = Operations {
        routing: LiveRoute {
            ports,
            servers: snapshot(registry).await,
        },
        managed: Managed {
            ports,
            logger: logger.as_ref().map(Arc::clone),
        },
        local: Local {
            ports,
            failure: OnceCell::new(),
        },
        warm_up,
        post: Post(ports, logger.as_deref()),
        log: details,
        byok: byok(ports, db.as_ref(), root_path),
        access: ports,
        hooks: Some(&hooks),
        request_logger: logger.as_deref(),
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
        let owners = core
            .registry
            .owners
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        self.servers
            .server_for_tool_name(name, &owners, self.policy(), &core.payload.stdio)
            .cloned()
    }
    fn server_owning_prefix(&self, name: &str) -> Option<MCPServer> {
        self.servers
            .server_owning_prefix(name, self.policy())
            .cloned()
    }
    fn exposes_tool(&self, server: &MCPServer, name: &str) -> bool {
        let owners = self
            .ports
            .mcp
            .core
            .registry
            .owners
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        server_exposes_tool(server, name, &owners, self.policy())
    }
}

fn warmup_context<'call>(
    ports: &'call Ports,
    input: &Invocation<'call>,
) -> (&'call RequestData, WarmUp<'call>) {
    let (data, root, client_ip) = match input {
        Invocation::Direct(call) => (call.request_data, call.root_path, call.client_ip),
        Invocation::Logged(call) => (call.request_data, call.root_path, call.client_ip),
    };
    (
        data,
        WarmUp {
            ports,
            root,
            client_ip,
        },
    )
}

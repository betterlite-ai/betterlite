mod tests;
use super::logs::callback_data;
use super::tokens::{database, rows};
use super::{
    Ports, call,
    execution::{Local, byok},
};
use crate::api::mcp_rest_tool_execution::failure::ToolCallFailure;
use crate::app::mcp::identity::access::registry::snapshot;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_models::decisions::Json;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::catalog_guard::headers::HeaderSanitizeContext;
use betterlite_server_mcp::mcp::ops_execution::call::CallToolRequest;
use betterlite_server_mcp::mcp::ops_execution::error::ExecutionError;
use betterlite_server_mcp::mcp::ops_execution::execute::Operations;
use betterlite_server_mcp::mcp::ops_execution::logging::{LogError, ToolCallLog};
use betterlite_server_mcp::mcp::ops_execution::route::RegistryRouting;
use betterlite_server_mcp::mcp::ops_execution::types::{
    Call, RequestData, StandardLoggingMcpToolCall,
};
use std::mem;
use std::sync::{Mutex, OnceLock, PoisonError};

impl From<ExecutionError<RestAccessError>> for ToolCallFailure {
    fn from(error: ExecutionError<RestAccessError>) -> Self {
        match error {
            ExecutionError::UpstreamAuth(challenge) => Self::UpstreamAuth(challenge),
            ExecutionError::Guardrail(hook) => Self::from(hook),
            ExecutionError::Cancelled => Self::from_log(LogError::Cancelled),
            ExecutionError::Log(log) => Self::from_log(log),
            ExecutionError::Access(access) => Self::from_access(access),
            ExecutionError::Internal {
                error_type,
                message,
            } => Self::Internal {
                error_type,
                message,
            },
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
pub(super) struct Details(Mutex<RequestData>, OnceLock<RequestData>);
impl From<&RequestData> for Details {
    fn from(data: &RequestData) -> Self {
        Self(Mutex::new(callback_data(data)), OnceLock::new())
    }
}
impl ToolCallLog for Details {
    fn set_tool_metadata(&self, metadata: &StandardLoggingMcpToolCall, model: &str) {
        let mut data = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        data.insert("model".to_owned(), Json::Text(model.to_owned()));
        if let Ok(value) = convert(metadata) {
            data.insert("mcp_tool_call_metadata".to_owned(), value);
        }
    }
    fn call_details(&self) -> Option<&RequestData> {
        Some(self.1.get_or_init(|| {
            let mut data = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            mem::take(&mut *data)
        }))
    }
}
impl Ports {
    pub(super) async fn routing(&self) -> (ServerRegistry, ToolOwners) {
        let live = &self.mcp.core.registry;
        let servers = snapshot(live).await;
        let owners = live.owners.read().unwrap_or_else(PoisonError::into_inner);
        (servers, owners.clone())
    }
}
type Reply = Result<ToolCallResult, ToolCallFailure>;

pub(super) enum Invocation<'a> {
    Direct(Call<'a>),
    Logged(CallToolRequest<'a>),
}
pub(super) async fn execute(ports: &Ports, input: Invocation<'_>) -> Reply {
    let (request_data, root_path) = match &input {
        Invocation::Direct(call) => (call.request_data, call.root_path),
        Invocation::Logged(call) => (call.request_data, call.root_path),
    };
    let core = &ports.mcp.core;
    let registry = &core.registry;
    let (servers, owners) = ports.routing().await;
    let store = rows(ports).map_err(ToolCallFailure::from_access)?;
    let db = database(ports, store.as_ref());
    let scan = ports.scan().await;
    let ops = Operations {
        routing: RegistryRouting {
            registry: &servers,
            owners: &owners,
            prefixes: &registry.prefixes,
            stdio: &core.payload.stdio,
        },
        managed: ports,
        local: Local {
            ports,
            failure: OnceLock::new(),
        },
        warm_up: ports,
        post: ports,
        log: Details::from(request_data),
        byok: byok(ports, db.as_ref(), root_path),
        access: ports,
        hooks: Some(ports.hooks.as_ref()),
        request_logger: None,
        header_context: &HeaderSanitizeContext::from(&scan),
    };
    let result = match input {
        Invocation::Direct(call) => Box::pin(ops.execute_mcp_tool(call)).await,
        Invocation::Logged(call) => Box::pin(ops.call_mcp_tool(call)).await,
    };
    let failure = ops.local.failure.into_inner();
    result.map_err(|error| failure.unwrap_or_else(|| ToolCallFailure::from(error)))
}

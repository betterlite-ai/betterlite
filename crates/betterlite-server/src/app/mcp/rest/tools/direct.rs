mod tests;

use super::{Ports, execution::byok, startup, tokens::rows};
use crate::api::mcp_rest_tool_execution::{failure::ToolCallFailure, ports::ExecuteToolCall};
use crate::app::mcp::identity::access::registry::snapshot;
use betterlite_mcp::{
    client::tools::result::ToolCallResult,
    registry::{servers::ServerRegistry, tool_owner::ToolOwners},
    rest_access::error::RestAccessError,
    wire_compat::tool_outcome::WireCompat,
};
use betterlite_models::decisions::Json;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::HeaderSanitizeContext,
    ops_auth::byok::DatabaseRead,
    ops_execution::{
        error::ExecutionError,
        execute::Operations,
        logging::{LogError, ToolCallLog},
        route::RegistryRouting,
        types::{Call, RequestData, StandardLoggingMcpToolCall},
    },
};
use std::{
    mem,
    sync::{Mutex, OnceLock, PoisonError},
};

impl<'call> From<ExecuteToolCall<'call>> for Call<'call> {
    fn from(input: ExecuteToolCall<'call>) -> Self {
        Self {
            name: input.name,
            arguments: input.arguments,
            allowed_servers: input.allowed_servers,
            requested_server_id: Some(input.requested_server_id),
            auth: input.auth,
            mcp_auth_header: input.mcp_auth_header.cloned(),
            server_auth_headers: Some(input.server_auth_headers),
            oauth2_headers: input.oauth2_headers,
            raw_headers: input.raw_headers,
            client_ip: input.client_ip,
            root_path: "",
            scalar_root_path: "",
            guardrail_context: Some(input.guardrail_context),
            request_data: input.request_data,
            wire_compat: WireCompat::Legacy,
            start_time: input.start_time,
        }
    }
}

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
                    None => Self::Internal {
                        error_type: "MCPToolCallError".to_owned(),
                        message: failure.to_string(),
                    },
                }
            }
        }
    }
}

// B4728 logs the final result. Execution adds server and cost metadata for the post-call guardrails.
pub(super) struct Details {
    pub data: Mutex<RequestData>,
    pub snapshot: OnceLock<RequestData>,
}
impl ToolCallLog for Details {
    fn set_tool_metadata(&self, metadata: &StandardLoggingMcpToolCall, model: &str) {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        data.insert("model".to_owned(), Json::Text(model.to_owned()));
        if let Ok(value) = convert(metadata) {
            data.insert("mcp_tool_call_metadata".to_owned(), value);
        }
    }
    fn call_details(&self) -> Option<&RequestData> {
        Some(self.snapshot.get_or_init(|| {
            let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
            mem::take(&mut *data)
        }))
    }
}

impl Ports {
    pub(super) async fn routing(&self) -> (ServerRegistry, ToolOwners) {
        let registry = &self.mcp.core.registry;
        let servers = snapshot(registry).await;
        let owners = registry
            .owners
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        (servers, owners.clone())
    }
}
type Reply = Result<ToolCallResult, ToolCallFailure>;

pub(super) async fn execute(ports: &Ports, call: Call<'_>) -> Reply {
    let core = &ports.mcp.core;
    let registry = &core.registry;
    startup::install(registry, &ports.upstream.listing).await;
    let (servers, owners) = ports.routing().await;
    let store = rows(ports).map_err(ToolCallFailure::from_access)?;
    let db = store.as_ref().map(|rows| DatabaseRead {
        rows,
        cipher: &registry.parts.cipher,
    });
    let data = Mutex::new(call.request_data.clone());
    let ops = Operations {
        routing: RegistryRouting {
            registry: &servers,
            owners: &owners,
            prefixes: &registry.prefixes,
            stdio: &core.payload.stdio,
        },
        managed: ports,
        local: ports,
        warm_up: ports,
        post: ports,
        log: Details {
            data,
            snapshot: OnceLock::new(),
        },
        byok: byok(ports, db.as_ref(), call.root_path),
        access: ports,
        hooks: Some(ports.hooks.as_ref()),
        request_logger: None,
        header_context: &HeaderSanitizeContext::from(ports),
    };
    Ok(Box::pin(ops.execute_mcp_tool(call)).await?)
}

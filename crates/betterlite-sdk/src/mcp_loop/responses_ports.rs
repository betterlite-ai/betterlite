use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_config::sections::responses_mcp_execute::Settings as ExecuteSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
};
use betterlite_core::api::responses_mcp_dispatch::gateway_ports::OwnedMcpExecute;
use betterlite_core::api::responses_mcp_execute::McpToolExecution;
use betterlite_core::api::responses_mcp_execute::logging::ExecutionLog;
use betterlite_core::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;

use super::convert::{McpServerSettings, resolve_servers};
use super::error::McpLoopSetupError;
use super::service::{McpService, McpServiceError, McpTransports};

// The tool round gets the same 300s bound the chat loop gives one execution round.
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(300);

// The session's MCP servers behind the ports the responses gateway reads, shared with the executor.
#[derive(Clone)]
pub struct ResponsesMcpPorts {
    service: Arc<McpService>,
}

#[derive(Debug, thiserror::Error)]
pub enum ResponsesPortsError {
    #[error(transparent)]
    Service(#[from] McpServiceError),
    #[error("the caller's auth could not be read as a JSON object: {0}")]
    Auth(#[source] serde_json::Error),
}

impl ResponsesMcpPorts {
    pub fn new(
        settings: BTreeMap<String, McpServerSettings>,
        transports: &McpTransports,
        clock: fn() -> i64,
    ) -> Result<Self, McpLoopSetupError> {
        let servers = resolve_servers(settings)?;
        Ok(Self {
            service: Arc::new(McpService::new(transports, servers, clock)),
        })
    }

    // The gateway executor over the same service, logged to itself as the chat loop's is.
    #[must_use]
    pub fn executor(&self) -> OwnedMcpExecute {
        let port: Arc<dyn McpToolExecution> = Arc::clone(&self.service);
        let logging: Arc<dyn ExecutionLog> = Arc::clone(&self.service);
        OwnedMcpExecute {
            port,
            logging,
            settings: ExecuteSettings::default(),
            limits: ApiLimits::default(),
            prefixes: PrefixPolicy::default(),
            timeout: TOOL_TIMEOUT,
        }
    }
}

#[async_trait]
impl McpToolListing for ResponsesMcpPorts {
    type Auth = UserAPIKeyAuth;
    type Error = ResponsesPortsError;

    #[cfg_attr(test, mutants::skip)]
    fn has_database(&self) -> bool {
        false
    }

    // The service only reads whether a caller is present, so the auth crosses as its JSON form.
    async fn list_tools(
        &self,
        request: &ToolListingRequest<'_, UserAPIKeyAuth>,
    ) -> Result<Vec<McpTool>, ResponsesPortsError> {
        let auth = auth_json(request.auth)?;
        let converted = ToolListingRequest {
            auth: auth.as_ref(),
            permissions: request.permissions,
            servers: request.servers,
            mcp_auth_header: request.mcp_auth_header,
            mcp_server_auth_headers: request.mcp_server_auth_headers,
            raw_headers: request.raw_headers,
            litellm_trace_id: request.litellm_trace_id,
            request_tags: request.request_tags,
            log_list_tools_to_spendlogs: request.log_list_tools_to_spendlogs,
            list_tools_log_source: request.list_tools_log_source,
        };
        self.service
            .list_tools(&converted)
            .await
            .map_err(ResponsesPortsError::from)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn allowed_servers(
        &self,
        request: &AllowedServersRequest<'_, UserAPIKeyAuth>,
    ) -> Result<Vec<MCPServer>, ResponsesPortsError> {
        self.service
            .allowed_servers(&AllowedServersRequest {
                auth: auth_json(request.auth)?.as_ref(),
                permissions: request.permissions,
                servers: request.servers,
            })
            .await
            .map_err(ResponsesPortsError::from)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn lookup_toolset(
        &self,
        request: &ToolsetLookupRequest<'_, UserAPIKeyAuth>,
    ) -> Result<ToolsetLookup, ResponsesPortsError> {
        self.service
            .lookup_toolset(&ToolsetLookupRequest {
                auth: auth_json(request.auth)?.as_ref(),
                name: request.name,
            })
            .await
            .map_err(ResponsesPortsError::from)
    }
}

impl McpServerRegistry for ResponsesMcpPorts {
    #[cfg_attr(test, mutants::skip)]
    fn registered_servers(&self) -> Vec<MCPServer> {
        self.service.registered_servers()
    }
}

// A Python session has no toolset database, so the catalog and the permission source answer empty.
#[async_trait]
impl ToolsetCatalog for ResponsesMcpPorts {
    type Error = Infallible;

    #[cfg_attr(test, mutants::skip)]
    fn has_database(&self) -> bool {
        <McpService as ToolsetCatalog>::has_database(self.service.as_ref())
    }

    #[cfg_attr(test, mutants::skip)]
    async fn toolset_by_name_cached(&self, name: &str) -> Result<Option<MCPToolset>, Infallible> {
        <McpService as ToolsetCatalog>::toolset_by_name_cached(self.service.as_ref(), name).await
    }
}

#[async_trait]
impl ToolsetPermissionSource for ResponsesMcpPorts {
    type Error = Infallible;

    #[cfg_attr(test, mutants::skip)]
    async fn resolve_toolset_permissions(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, Infallible> {
        <McpService as ToolsetPermissionSource>::resolve_toolset_permissions(
            self.service.as_ref(),
            ids,
        )
        .await
    }
}

#[cfg_attr(test, mutants::skip)]
fn auth_json(auth: Option<&UserAPIKeyAuth>) -> Result<Option<Json>, ResponsesPortsError> {
    let Some(found) = auth else {
        return Ok(None);
    };
    let encoded = serde_json::to_value(found).map_err(ResponsesPortsError::Auth)?;
    let converted = serde_json::from_value(encoded).map_err(ResponsesPortsError::Auth)?;
    Ok(Some(converted))
}

mod tests;

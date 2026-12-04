use std::collections::BTreeMap;
use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_core::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
};
use betterlite_core::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use betterlite_mcp::rest_access::headers::server_auth_header;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use secrecy::ExposeSecret as _;

use super::service::{McpService, McpServiceError};

#[async_trait]
impl McpToolListing for McpService {
    type Auth = Json;
    type Error = McpServiceError;

    fn has_database(&self) -> bool {
        false
    }

    // _get_mcp_tools_from_manager: every selected server lists its tools under the server prefix.
    async fn list_tools(
        &self,
        request: &ToolListingRequest<'_, Json>,
    ) -> Result<Vec<McpTool>, McpServiceError> {
        let selected = self.select(request.servers, request.auth.is_some())?;
        let mut tools = Vec::new();
        for server in selected {
            let shared = request.mcp_auth_header.map(|value| value.expose_secret());
            let auth = server_auth_header(&server.record, request.mcp_server_auth_headers, shared);
            tools.extend(self.list_one(server, auth, request.raw_headers).await);
        }
        Ok(tools)
    }

    async fn allowed_servers(
        &self,
        request: &AllowedServersRequest<'_, Json>,
    ) -> Result<Vec<MCPServer>, McpServiceError> {
        let selected = self.select(request.servers, request.auth.is_some())?;
        Ok(selected
            .into_iter()
            .map(|server| server.record.clone())
            .collect())
    }

    async fn lookup_toolset(
        &self,
        _request: &ToolsetLookupRequest<'_, Json>,
    ) -> Result<ToolsetLookup, McpServiceError> {
        Ok(ToolsetLookup::Missing)
    }
}

impl McpServerRegistry for McpService {
    fn registered_servers(&self) -> Vec<MCPServer> {
        self.servers
            .iter()
            .map(|server| server.record.clone())
            .collect()
    }
}

// The native session has no toolset database, so the catalog and the permission source are empty.
#[async_trait]
impl ToolsetCatalog for McpService {
    type Error = Infallible;

    fn has_database(&self) -> bool {
        false
    }

    async fn toolset_by_name_cached(&self, _name: &str) -> Result<Option<MCPToolset>, Infallible> {
        Ok(None)
    }
}

#[async_trait]
impl ToolsetPermissionSource for McpService {
    type Error = Infallible;

    async fn resolve_toolset_permissions(
        &self,
        _ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, Infallible> {
        Ok(BTreeMap::new())
    }
}

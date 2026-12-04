use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_core::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
};
use betterlite_core::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;

use super::Input;

#[derive(Debug, thiserror::Error)]
#[error("the oracle listing never fails")]
pub(super) struct ScriptError;

// The manager's listing as the messages loop reads it: the scripted tools and the allowed servers.
pub(super) struct Listing<'input> {
    input: &'input Input,
}

impl<'input> Listing<'input> {
    pub(super) fn new(input: &'input Input) -> Self {
        Self { input }
    }
}

#[async_trait]
impl McpToolListing for Listing<'_> {
    type Auth = UserAPIKeyAuth;
    type Error = ScriptError;

    fn has_database(&self) -> bool {
        false
    }

    async fn list_tools(
        &self,
        _request: &ToolListingRequest<'_, UserAPIKeyAuth>,
    ) -> Result<Vec<McpTool>, ScriptError> {
        Ok(self.input.fetched_tools.clone())
    }

    async fn allowed_servers(
        &self,
        request: &AllowedServersRequest<'_, UserAPIKeyAuth>,
    ) -> Result<Vec<MCPServer>, ScriptError> {
        let allowed: Vec<MCPServer> = self
            .input
            .servers
            .iter()
            .filter(|server| {
                self.input
                    .allowed_server_ids
                    .contains(&server.fields.server_id)
            })
            .cloned()
            .collect();
        let filtered = match request.servers {
            None => allowed,
            Some(names) => allowed
                .into_iter()
                .filter(|server| names.iter().any(|name| answers_to(server, name)))
                .collect(),
        };
        Ok(filtered)
    }

    async fn lookup_toolset(
        &self,
        _request: &ToolsetLookupRequest<'_, UserAPIKeyAuth>,
    ) -> Result<ToolsetLookup, ScriptError> {
        Ok(ToolsetLookup::Missing)
    }
}

pub(super) struct Registry<'input> {
    input: &'input Input,
}

impl<'input> Registry<'input> {
    pub(super) fn new(input: &'input Input) -> Self {
        Self { input }
    }
}

impl McpServerRegistry for Registry<'_> {
    fn registered_servers(&self) -> Vec<MCPServer> {
        self.input.servers.clone()
    }
}

pub(super) struct Catalog;

#[async_trait]
impl ToolsetCatalog for Catalog {
    type Error = ScriptError;

    fn has_database(&self) -> bool {
        false
    }

    async fn toolset_by_name_cached(&self, _name: &str) -> Result<Option<MCPToolset>, ScriptError> {
        Ok(None)
    }
}

pub(super) struct Permissions;

#[async_trait]
impl ToolsetPermissionSource for Permissions {
    type Error = ScriptError;

    async fn resolve_toolset_permissions(
        &self,
        _toolset_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, ScriptError> {
        Ok(BTreeMap::new())
    }
}

pub(super) fn answers_to(server: &MCPServer, name: &str) -> bool {
    let fields = &server.fields;
    fields.alias.as_deref() == Some(name)
        || fields.server_name.as_deref() == Some(name)
        || fields.name == name
}

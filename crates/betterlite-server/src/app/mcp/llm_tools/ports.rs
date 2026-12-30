use super::listing::{self, Listed, ListingError};
use super::{MCPServer, McpLlmTools};
use crate::app::mcp::identity::access::registry::union;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::user_api_key_has_admin_view;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_core::api::{
    responses_mcp_discovery::{
        AllowedServersRequest as Allowed, McpToolListing, ToolListingRequest as Listing,
        ToolsetLookup, ToolsetLookupRequest as Lookup,
    },
    responses_mcp_selection::ports::{McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource},
};
use betterlite_mcp::{
    allowed_union::{UnionError, toolsets::ToolsetPermissions as _},
    tools::schemas::McpTool,
    toolset_cache::lookup::toolset_by_name_cached,
};
use betterlite_server_mcp::mcp::ops_listing::{error::OperationsError, scope::Scope as _};
use std::{collections::BTreeMap, fmt::Display};

pub(super) fn failed<E>(error: E) -> UnionError
where
    E: Display,
{
    tracing::warn!(%error, "MCP access or listing failed");
    UnionError::Failed(error.to_string())
}

impl<A> McpServerRegistry for McpLlmTools<A> {
    fn registered_servers(&self) -> Vec<MCPServer> {
        self.servers.to_vec()
    }
}
#[async_trait]
impl<A> ToolsetCatalog for McpLlmTools<A> {
    type Error = UnionError;
    fn has_database(&self) -> bool {
        (self.lookup_area)().is_ok_and(|area| area.tokens.credentials.stores.is_some())
    }
    async fn toolset_by_name_cached(&self, name: &str) -> Result<Option<MCPToolset>, UnionError> {
        let area = (self.lookup_area)()?;
        let callers = area.identity.callers.as_ref().map_err(failed)?;
        let data = callers.sources.snapshot().await?;
        let Some(store) = data.tools.as_ref() else {
            return Ok(None);
        };
        let models = data.models();
        let view = data.view(&models);
        toolset_by_name_cached(&union(&view).cache, store, name)
            .await
            .map_err(failed)
    }
}
#[async_trait]
impl<A> ToolsetPermissionSource for McpLlmTools<A> {
    type Error = UnionError;
    async fn resolve_toolset_permissions(
        &self,
        toolset_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, UnionError> {
        let area = (self.lookup_area)()?;
        let callers = area.identity.callers.as_ref().map_err(failed)?;
        let data = callers.sources.snapshot().await?;
        let models = data.models();
        let view = data.view(&models);
        union(&view)
            .resolve_toolset_permissions(toolset_ids, false)
            .await
    }
}
#[async_trait]
impl<A> McpToolListing for McpLlmTools<A>
where
    A: Clone + Send + Sync,
{
    type Auth = A;
    type Error = ListingError;
    fn has_database(&self) -> bool {
        ToolsetCatalog::has_database(self)
    }
    async fn list_tools(&self, request: &Listing<'_, A>) -> Listed<Vec<McpTool>> {
        listing::list(self, request).await
    }
    async fn allowed_servers(&self, request: &Allowed<'_, A>) -> Listed<Vec<MCPServer>> {
        let ports = self.services()?;
        let key = listing::effective(&ports, self.key.as_deref(), request.permissions).await?;
        let scoped = listing::request(&ports, key.as_ref(), request.servers);
        let servers = (&ports).servers(&scoped).await;
        servers.map_err(|error| ListingError::Operations(OperationsError::Scope(error)))
    }
    async fn lookup_toolset(&self, request: &Lookup<'_, A>) -> Listed<ToolsetLookup> {
        let Some(row) = self.toolset_by_name_cached(request.name).await? else {
            return Ok(ToolsetLookup::Missing);
        };
        let Some(key) = self.key.as_deref() else {
            return Ok(ToolsetLookup::Denied);
        };
        let area = (self.lookup_area)()?;
        let callers = area.identity.callers.as_ref().map_err(failed)?;
        let data = callers.sources.snapshot().await?;
        let models = data.models();
        let view = data.view(&models);
        let grants = Box::pin(view.session().granted_toolset_ids(key)).await;
        if user_api_key_has_admin_view(key) || grants.contains(&row.toolset_id) {
            Ok(ToolsetLookup::Found {
                toolset_id: row.toolset_id,
            })
        } else {
            Ok(ToolsetLookup::Denied)
        }
    }
}

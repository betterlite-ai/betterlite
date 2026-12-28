use super::{McpLlmTools, listing};
use crate::app::mcp::{
    identity::access::registry::union, state::McpState, toolsets::cache::AuthToolsetCache,
};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth as Auth, user_api_key_has_admin_view};
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_core::api::{
    responses_mcp_discovery::{
        AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup,
        ToolsetLookupRequest,
    },
    responses_mcp_selection::ports::{McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource},
};
use betterlite_mcp::{
    allowed_union::{UnionError, toolsets::ToolsetPermissions as _},
    server_record::MCPServer,
    tool_access::{ToolAccess, checks::tool_is_granted},
    tools::schemas::McpTool,
    toolset_cache::lookup::toolset_by_name_cached,
};
use betterlite_server_mcp::mcp::{
    tool_precheck::checks::KeyTeamToolAccess, tool_session_reads::LiveToolReads,
};
use std::{collections::BTreeMap, fmt::Display, sync::Arc};

pub(super) fn failed<E: Display>(error: E) -> UnionError {
    tracing::warn!(%error, "MCP access or listing failed");
    UnionError::Failed(error.to_string())
}

impl<A: Send + Sync> McpServerRegistry for McpLlmTools<A> {
    fn registered_servers(&self) -> Vec<MCPServer> {
        let Ok(mcp) = self.area() else {
            return Vec::new();
        };
        let Ok(servers) = mcp.core.registry.servers.try_read() else {
            return Vec::new();
        };
        servers.get_registry().into_iter().cloned().collect()
    }
}
#[async_trait]
impl<A: Send + Sync> ToolsetCatalog for McpLlmTools<A> {
    type Error = UnionError;
    fn has_database(&self) -> bool {
        self.area()
            .is_ok_and(|area| area.tokens.credentials.stores.is_some())
    }
    async fn toolset_by_name_cached(&self, name: &str) -> Result<Option<MCPToolset>, UnionError> {
        let area = self.area()?;
        let callers = area.identity.callers.as_ref().map_err(failed)?;
        let data = callers.sources.snapshot().await?;
        let Some(store) = data.tools.as_ref() else {
            return Ok(None);
        };
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| failed("MCP unavailable"))?;
        let cache = AuthToolsetCache {
            cache: Arc::clone(&shared.auth_cache),
        };
        toolset_by_name_cached(&cache, store, name)
            .await
            .map_err(failed)
    }
}
#[async_trait]
impl<A: Send + Sync> ToolsetPermissionSource for McpLlmTools<A> {
    type Error = UnionError;
    async fn resolve_toolset_permissions(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, UnionError> {
        let area = self.area()?;
        let callers = area.identity.callers.as_ref().map_err(failed)?;
        let data = callers.sources.snapshot().await?;
        let models = data.models();
        let view = data.view(&models);
        union(&view).resolve_toolset_permissions(ids, false).await
    }
}
#[async_trait]
impl<A: Clone + Send + Sync> McpToolListing for McpLlmTools<A> {
    type Auth = A;
    type Error = UnionError;
    fn has_database(&self) -> bool {
        ToolsetCatalog::has_database(self)
    }
    async fn list_tools(
        &self,
        input: &ToolListingRequest<'_, A>,
    ) -> Result<Vec<McpTool>, UnionError> {
        let area = self.area()?;
        listing::list(&area, self.key.as_deref(), input).await
    }
    async fn allowed_servers(
        &self,
        input: &AllowedServersRequest<'_, A>,
    ) -> Result<Vec<MCPServer>, UnionError> {
        let area = self.area()?;
        listing::servers(&area, self.key.as_deref(), input.servers, input.permissions)
            .await
            .map_err(failed)
    }
    async fn lookup_toolset(
        &self,
        input: &ToolsetLookupRequest<'_, A>,
    ) -> Result<ToolsetLookup, UnionError> {
        let Some(row) = self.toolset_by_name_cached(input.name).await? else {
            return Ok(ToolsetLookup::Missing);
        };
        let Some(key) = self.key.as_deref() else {
            return Ok(ToolsetLookup::Denied);
        };
        let area = self.area()?;
        let callers = area.identity.callers.as_ref().map_err(failed)?;
        let data = callers.sources.snapshot().await?;
        let models = data.models();
        let view = data.view(&models);
        let grants = view.session().granted_toolset_ids(key).await;
        if user_api_key_has_admin_view(key) || grants.contains(&row.toolset_id) {
            Ok(ToolsetLookup::Found {
                toolset_id: row.toolset_id,
            })
        } else {
            Ok(ToolsetLookup::Denied)
        }
    }
}

pub(super) async fn permissions(
    area: &McpState,
    id: &str,
    key: Option<&Auth>,
) -> Result<Option<Vec<String>>, UnionError> {
    let callers = area.identity.callers.as_ref().map_err(failed)?;
    let data = callers.sources.snapshot().await?;
    let models = data.models();
    let view = &data.view(&models);
    let checker = ToolAccess {
        access: view.session().access,
        tools: LiveToolReads {
            permissions: view,
            registry: view,
        },
    };
    Box::pin(checker.allowed_tools_for_server(id, key, false))
        .await
        .map_err(failed)
}
#[async_trait]
impl<A: Send + Sync> KeyTeamToolAccess for McpLlmTools<A> {
    type Error = UnionError;
    async fn is_tool_allowed_for_server(
        &self,
        name: &str,
        id: &str,
        key: &Auth,
    ) -> Result<bool, UnionError> {
        let area = self.area()?;
        let allowed = permissions(&area, id, Some(key)).await?;
        Ok(tool_is_granted(name, allowed.as_deref()))
    }
}

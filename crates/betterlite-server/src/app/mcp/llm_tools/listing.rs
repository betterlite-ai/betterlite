use super::{
    McpLlmTools,
    ports::{failed, permissions},
};
use crate::app::mcp::{identity::access::registry::union, state::McpState};
use betterlite_auth::{
    resolved_key::auth::UserAPIKeyAuth as Auth, source_auth::with_explicit_grants_only,
};
use betterlite_core::api::{
    responses_mcp_discovery::ToolListingRequest,
    responses_mcp_selection::records::McpPermissionContext,
};
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_mcp::{
    access::{AccessScope, ServerAccess},
    access_group_servers::servers_from_access_groups,
    allowed_union::UnionError,
    registry::permissions::PermissionExpansion as _,
    server_record::MCPServer,
    tools::schemas::McpTool,
};
use betterlite_models::decisions::Json;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::HeaderSanitizeContext,
    ops_auth::{HeaderInput, byok::ByokChecks},
    ops_listing::{
        Request,
        error::OperationsError,
        logging::{Disabled, SpendLog},
        scope::Scope,
    },
    ops_scoping::{
        denial::{Denial, denied_access},
        resolution::{ScopeError, ScopeRequest, allowed_servers, reachable_servers},
    },
};
use secrecy::SecretString;
use std::collections::BTreeMap;

pub(super) fn raw(headers: Option<&BTreeMap<String, String>>) -> Vec<(String, SecretString)> {
    headers
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), SecretString::from(value.as_str())))
        .collect()
}
pub(super) fn rows(area: &McpState) -> Result<Option<McpTableStore<'_>>, UnionError> {
    let Some(stores) = &area.tokens.credentials.stores else {
        return Ok(None);
    };
    McpTableStore::new(Some(stores.client()), redis_config_change_publisher(None))
        .map(Some)
        .map_err(failed)
}
pub(super) fn byok<'a, T>(
    area: &'a McpState,
    database: Option<&'a T>,
    root_path: &'a str,
) -> ByokChecks<'a, T> {
    let settings = &area.core.settings;
    let proxy_base_url = settings.proxy_base_url.as_deref().unwrap_or_default();
    ByokChecks {
        database,
        cache: &area.core.registry.byok_credentials,
        proxy_base_url,
        root_path,
    }
}
pub(super) async fn servers(
    area: &McpState,
    key: Option<&Auth>,
    names: Option<&[String]>,
    scope: Option<&McpPermissionContext>,
) -> Result<Vec<MCPServer>, ScopeError> {
    let callers = area.identity.callers.as_ref().map_err(failed)?;
    let data = callers.sources.snapshot().await?;
    let models = data.models();
    let view = data.view(&models);
    let registry = &area.core.registry;
    let store = rows(area)?;
    let groups = |group| {
        let db = store.as_ref();
        async move { servers_from_access_groups(&registry.servers, db, &[group], false).await }
    };
    let request = ScopeRequest {
        names,
        client_ip: None,
        policy: &registry.prefixes,
    };
    let union_view = union(&view);
    if let Some(ids) = scope
        .filter(|scope| scope.explicit_grants_only)
        .and_then(|s| s.object_permission.as_ref())
        .and_then(|row| row.mcp_servers.0.as_ref())
    {
        let expanded = union_view.registry.expand_permission_list(ids);
        let mut granted = Box::pin(union_view.allowed_servers(key, None)).await?;
        granted.retain(|id| expanded.contains(id));
        let access = ServerAccess {
            server_ids: granted,
            scope: AccessScope::Scoped,
        };
        let scoped = key.cloned().map(with_explicit_grants_only);
        let allowed = Box::pin(union_view.allowed_servers(scoped.as_ref(), Some(access))).await?;
        return Ok(reachable_servers(union_view.registry, &allowed, None));
    }
    Box::pin(allowed_servers(&union_view, key, &request, groups)).await
}
pub(super) struct Access<'a>(
    pub(super) &'a McpState,
    pub(super) Option<&'a McpPermissionContext>,
);
impl Scope for Access<'_> {
    type Error = UnionError;
    async fn servers(&self, r: &Request<'_>) -> Result<Vec<MCPServer>, Denial> {
        let selected = servers(self.0, r.headers.auth, r.names, self.1).await?;
        if let Some(names) = r.names
            && !names.is_empty()
            && selected.is_empty()
        {
            let probe = servers(self.0, r.headers.auth, r.names, self.1);
            return Err(denied_access(names, None, probe, &self.0.core.registry.prefixes).await);
        }
        Ok(selected)
    }
    async fn tools(
        &self,
        server: &MCPServer,
        auth: Option<&Auth>,
    ) -> Result<Option<Vec<String>>, UnionError> {
        let id = &server.fields.server_id;
        let effective = auth.cloned().map(|key| {
            if self.1.is_some_and(|scope| scope.explicit_grants_only) {
                with_explicit_grants_only(key)
            } else {
                key
            }
        });
        let allowed = permissions(self.0, id, effective.as_ref()).await?;
        let grants = self
            .1
            .and_then(|scope| scope.object_permission.as_ref())
            .and_then(|row| row.mcp_tool_permissions.as_ref());
        let Some(names) = grants.and_then(|tools| tools.get(id)) else {
            return Ok(allowed);
        };
        let Some(mut tools) = allowed else {
            return Ok(Some(names.clone()));
        };
        tools.retain(|name| names.contains(name));
        Ok(Some(tools))
    }
}

pub(super) async fn list<A: Sync>(
    adapter: &McpLlmTools<A>,
    input: &ToolListingRequest<'_, A>,
) -> Result<Vec<McpTool>, UnionError> {
    let area = adapter.area()?;
    let services = adapter.services()?;
    let upstream = area.upstream.as_ref().map_err(failed)?;
    let request = Request {
        headers: HeaderInput {
            per_server: input.mcp_server_auth_headers,
            fallback: input.mcp_auth_header,
            oauth: None,
            raw: &raw(input.raw_headers),
            auth: adapter.key.as_deref(),
            scope: None,
        },
        names: input.servers,
        client_ip: None,
        root_path: &upstream.clients.settings.scalar_root_path,
        proxy_mode: false,
    };
    let scope = Access(&area, input.permissions);
    let result = if input.log_list_tools_to_spendlogs {
        let tags: Vec<_> = input
            .request_tags
            .iter()
            .filter_map(|tag| {
                if let Json::Text(text) = tag {
                    Some(text.clone())
                } else {
                    None
                }
            })
            .collect();
        let log = SpendLog {
            sink: &services,
            source: Some(input.list_tools_log_source),
            trace_id: input.litellm_trace_id,
            tags: Some(&tags),
            header_policy: HeaderSanitizeContext {
                upstream_credential_names: &adapter.credential_names(),
                identity_header_names: &adapter.identity_headers,
                custom_key_header_name: adapter.key_header.as_deref(),
                client_side_auth_header_name: &adapter.settings.header_name,
            },
        };
        Box::pin(services.model_tools(&request, scope, log)).await
    } else {
        Box::pin(services.model_tools(&request, scope, Disabled)).await
    };
    let tools = result.map_err(|error| {
        if let OperationsError::Scope(Denial::Forbidden { detail }) = &error {
            let _first = adapter.denied.set(detail.clone());
        }
        failed(error)
    })?;
    serde_json::to_value(tools)
        .and_then(serde_json::from_value)
        .map_err(failed)
}

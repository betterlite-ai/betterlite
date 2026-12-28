use super::ports::{failed, permissions};
use crate::app::mcp::{
    identity::access::registry::union, state::McpState, upstream::listing::Listing,
};
use betterlite_auth::{admitted_key::key_identity, resolved_key::auth::UserAPIKeyAuth as Auth};
use betterlite_core::api::{
    responses_mcp_discovery::ToolListingRequest,
    responses_mcp_selection::records::McpPermissionContext,
};
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_mcp::registry::permissions::PermissionExpansion as _;
use betterlite_mcp::{
    access_group_servers::servers_from_access_groups, allowed_union::UnionError,
    credentials::AuthValue, outbound_credentials::collaborators::OAuthTokenStore as _,
    registry::tool_owner::server_exposes_tool, request_context::McpContext,
    server_record::MCPServer, tools::schemas::McpTool,
};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::{
    catalog_guard::types::MCPTool,
    ops_auth::{
        HeaderInput, ServerAuth,
        byok::{ByokChecks, DatabaseRead},
    },
    ops_listing::{
        Operations, Request,
        backend::{Backend, DiscoveryItems, DiscoveryKind, ServerCall},
        credentials::StoredCredentials,
        logging::Disabled,
        scope::Scope,
    },
    ops_scoping::{
        denial::Denial,
        resolution::{ScopeError, ScopeRequest, allowed_servers},
    },
    tool_listing::{
        ListingRequest,
        error::{Failure, ListingError, map_failure},
    },
    upstream_client::Caller,
};
use secrecy::SecretString;
use std::{collections::BTreeMap, sync::PoisonError};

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
    let mut allowed = Box::pin(allowed_servers(&union_view, key, &request, groups)).await?;
    if let Some(ids) = scope
        .and_then(|s| s.object_permission.as_ref())
        .and_then(|row| row.mcp_servers.0.as_ref())
    {
        let expanded = union_view.registry.expand_permission_list(ids);
        allowed.retain(|server| expanded.contains(&server.fields.server_id));
    }
    Ok(allowed)
}
pub(super) struct Access<'a>(
    pub(super) &'a McpState,
    pub(super) Option<&'a McpPermissionContext>,
);
impl Scope for Access<'_> {
    type Error = UnionError;
    async fn servers(&self, r: &Request<'_>) -> Result<Vec<MCPServer>, Denial> {
        Ok(servers(self.0, r.headers.auth, r.names, self.1).await?)
    }
    async fn tools(
        &self,
        server: &MCPServer,
        auth: Option<&Auth>,
    ) -> Result<Option<Vec<String>>, UnionError> {
        let id = &server.fields.server_id;
        let allowed = permissions(self.0, id, auth).await?;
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
pub(super) struct Catalog<'a>(pub(super) &'a Listing);
impl Backend for Catalog<'_> {
    async fn tools(
        &self,
        call: ServerCall<'_, '_>,
        context: &mut McpContext,
    ) -> Result<Vec<MCPTool>, ListingError> {
        let auth = call.headers.auth.map(|header| match header {
            ServerAuth::Token(t) => AuthValue::Text(t),
            ServerAuth::Headers(h) => AuthValue::Headers(h),
        });
        let req = call.request;
        let input = ListingRequest {
            mcp_auth_header: auth.as_ref(),
            extra_headers: call.headers.extra.unwrap_or_default(),
            add_prefix: true,
            caller: Caller {
                auth: req.headers.auth,
                raw_headers: req.headers.raw,
                client_ip: req.client_ip,
                root_path: req.root_path,
            },
            oauth2_headers: req.headers.oauth,
            logging: None,
        };
        let tools = Box::pin(self.0.server_tools(call.server, &input, context)).await?;
        serde_json::to_value(tools)
            .and_then(serde_json::from_value)
            .map_err(|error| map_failure(Failure::Json(error), &call.server.fields.name, false))
    }
    async fn discover(&self, _kind: DiscoveryKind, _call: ServerCall<'_, '_>) -> DiscoveryItems {
        DiscoveryItems::default()
    }
    fn exposes(&self, server: &MCPServer, name: &str) -> bool {
        let owners = self.0.owners.lock().unwrap_or_else(PoisonError::into_inner);
        server_exposes_tool(server, name, &owners, &self.0.prefix_policy)
    }
}
pub(super) async fn list<A: Sync>(
    area: &McpState,
    key: Option<&Auth>,
    input: &ToolListingRequest<'_, A>,
) -> Result<Vec<McpTool>, UnionError> {
    let upstream = area.upstream.as_ref().map_err(failed)?;
    let headers = raw(input.raw_headers);
    let request = Request {
        headers: HeaderInput {
            per_server: input.mcp_server_auth_headers,
            fallback: input.mcp_auth_header,
            oauth: None,
            raw: &headers,
            auth: key,
            scope: None,
        },
        names: input.servers,
        client_ip: None,
        root_path: &upstream.clients.settings.scalar_root_path,
        proxy_mode: false,
    };
    if input.log_list_tools_to_spendlogs {
        tracing::debug!(source=input.list_tools_log_source,trace_id=input.litellm_trace_id,tags=?input.request_tags,"listing MCP tools");
    }
    collect(area, &request, input.permissions).await
}
async fn collect(
    area: &McpState,
    request: &Request<'_>,
    scope: Option<&McpPermissionContext>,
) -> Result<Vec<McpTool>, UnionError> {
    let upstream = area.upstream.as_ref().map_err(failed)?;
    let registry = &area.core.registry;
    let cipher = &registry.parts.cipher;
    let store = rows(area)?;
    let database = store.as_ref().map(|rows| DatabaseRead { rows, cipher });
    let resolve = |server: MCPServer, auth: Option<Auth>, _tokens| async move {
        let user = key_identity(auth.as_ref()?).user_id?;
        let tokens = &area.tokens.caches.oauth;
        let stored = tokens.fetch(user, &server.fields.server_id).await;
        stored.ok().flatten().map(|token| token.access_token)
    };
    let operations = Operations {
        credentials: StoredCredentials {
            rows: store.as_ref(),
            cipher,
            byok: byok(area, database.as_ref(), request.root_path),
            resolve,
        },
        source: Catalog(&upstream.listing),
        access: Access(area, scope),
        log: Disabled,
        prefixes: registry.prefixes.clone(),
        timeout: upstream.listing.timeout,
    };
    let pending = Box::pin(operations.get_tools(request));
    let catalog = pending.await.map_err(failed)?;
    serde_json::to_value(catalog.tools)
        .and_then(serde_json::from_value)
        .map_err(failed)
}

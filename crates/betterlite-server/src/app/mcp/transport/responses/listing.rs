use super::{Arc, Caller, IgnoredAny, McpLlmTools, McpTool, Ports, UserAPIKeyAuth};
use crate::app::mcp::llm_tools::listing::ListingError;
use crate::app::mcp::transport::scope::LiveScope;
use async_trait::async_trait;
use betterlite_auth::{
    source_auth::with_explicit_grants_only,
    toolset_scope::{scope_to_toolset, toolset_view},
};
use betterlite_core::api::{
    responses_create::error::ListingFailure,
    responses_mcp_discovery::{
        AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup,
        ToolsetLookupRequest,
    },
    responses_mcp_dispatch::interception::{DispatchPolicy as _, input::tag_texts},
    responses_mcp_selection::records::{McpPermissionContext, TOOLSET_SCOPE_ID},
};
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::registry::permissions::PermissionExpansion as _;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::HeaderSanitizeContext,
    ops_auth::HeaderInput,
    ops_listing::{Request, error::OperationsError, logging::SpendLog, scope::Scope as _},
};
use secrecy::SecretString;

pub(super) struct AppListing<'call> {
    pub(super) ports: &'call Ports,
    pub(super) names: [String; 1],
    pub(super) caller: &'call Caller,
    pub(super) gateway: &'call McpLlmTools<IgnoredAny>,
}

impl AppListing<'_> {
    async fn scoped_key(
        &self,
        permissions: Option<&McpPermissionContext>,
    ) -> Result<Arc<UserAPIKeyAuth>, ListingFailure> {
        let key = &self.caller.auth;
        let scope = permissions.filter(|context| context.explicit_grants_only);
        let row = scope.and_then(|context| context.object_permission.as_ref());
        let Some(selected) = row.filter(|_| !toolset_view(key).opts_out_of_mcp.0) else {
            return Ok(Arc::clone(key));
        };
        let own = McpAuth::from_auth(key)
            .map_err(ListingFailure::Decode)?
            .object_permission
            .and_then(|direct| direct.mcp_tool_permissions);
        let registry = self.ports.mcp.core.registry.servers.read().await;
        // A server reached through an access group still needs its direct tool restrictions.
        let mut grants = registry.expand_tool_permissions(own.as_ref());
        for (id, tools) in registry.expand_tool_permissions(selected.mcp_tool_permissions.as_ref())
        {
            grants.entry(id).or_default().extend(tools);
        }
        let scoped = scope_to_toolset(key, TOOLSET_SCOPE_ID, &grants);
        Ok(Arc::new(with_explicit_grants_only(scoped)))
    }

    fn request<'call>(
        &'call self,
        auth: &'call UserAPIKeyAuth,
        names: Option<&'call [String]>,
    ) -> Request<'call> {
        let [name] = &self.names;
        Request {
            headers: HeaderInput {
                auth: Some(auth),
                raw: &[],
                per_server: None,
                fallback: None,
                oauth: None,
                scope: None,
            },
            // Keep the registered name intact even if its decoded path segment contains a slash.
            names: name
                .contains('/')
                .then_some(self.names.as_slice())
                .or(names),
            client_ip: self.caller.address.as_deref(),
            root_path: &self.ports.upstream.clients.settings.scalar_root_path,
            proxy_mode: false,
        }
    }
}

#[async_trait]
impl McpToolListing for AppListing<'_> {
    type Auth = IgnoredAny;
    type Error = ListingFailure;

    fn has_database(&self) -> bool {
        let [name] = &self.names;
        !name.contains('/') && self.gateway.has_database()
    }

    async fn lookup_toolset(
        &self,
        request: &ToolsetLookupRequest<'_, IgnoredAny>,
    ) -> Result<ToolsetLookup, ListingFailure> {
        self.gateway
            .lookup_toolset(request)
            .await
            .map_err(McpLlmTools::listing)
    }

    async fn list_tools(
        &self,
        input: &ToolListingRequest<'_, IgnoredAny>,
    ) -> Result<Vec<McpTool>, ListingFailure> {
        let raw: Vec<_> = input
            .raw_headers
            .into_iter()
            .flatten()
            .map(|(key, value)| (key.clone(), SecretString::from(value.as_str())))
            .collect();
        let key = self.scoped_key(input.permissions).await?;
        let mut request = self.request(&key, input.servers);
        request.headers.per_server = input.mcp_server_auth_headers;
        request.headers.fallback = input.mcp_auth_header;
        request.headers.raw = &raw;
        let tags = tag_texts(input.request_tags);
        let spend = SpendLog {
            sink: self.ports,
            source: Some(input.list_tools_log_source),
            trace_id: input.litellm_trace_id,
            tags: Some(&tags),
            header_policy: HeaderSanitizeContext::from(&self.gateway.scan),
        };
        let tools = Box::pin(self.ports.model_tools(&request, spend))
            .await
            .map_err(McpLlmTools::listing)?;
        let encoded = serde_json::to_value(tools).map_err(ListingFailure::Json)?;
        serde_json::from_value(encoded).map_err(ListingFailure::Json)
    }

    async fn allowed_servers(
        &self,
        input: &AllowedServersRequest<'_, IgnoredAny>,
    ) -> Result<Vec<MCPServer>, ListingFailure> {
        let key = self.scoped_key(input.permissions).await?;
        LiveScope(self.ports)
            .servers(&self.request(&key, input.servers))
            .await
            .map_err(|error| {
                McpLlmTools::listing(ListingError::Operations(OperationsError::Scope(error)))
            })
    }
}

use std::collections::BTreeMap;

use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;

use crate::api::api_boundaries::ApiLimits;
use crate::api::responses_mcp_selection::permissions::apply_toolset_permissions;
use crate::api::responses_mcp_selection::ports::{McpServerRegistry, ToolsetPermissionSource};
use crate::api::responses_mcp_selection::records::McpPermissionContext;
use crate::api::responses_mcp_selection::tools::{deduplicate_mcp_tools, filter_by_allowed_tools};

use super::error::ResponsesMcpDiscoveryError;
use super::limits::check_input;
use super::records::{
    DiscoverySettings, McpRequestContext, OpenAiDiscoveryResult, ResponsesMcpDiscoveryInput,
    ResponsesMcpDiscoveryResult,
};
use super::servers::{ResolvedServers, gateway_server_names, resolve_servers, server_display_name};
use super::transform::{McpOpenAiTool, ToolTargetFormat, transform_mcp_tools};
use super::{AllowedServersRequest, McpToolListing, ToolListingRequest};

// _get_tools_from_mcp_servers' list_tools_log_source for the responses surface
pub const LIST_TOOLS_LOG_SOURCE: &str = "responses";

pub struct ResponsesMcpDiscovery<Listing, Permissions, Registry> {
    pub listing: Listing,
    pub permissions: Permissions,
    pub registry: Registry,
    pub settings: DiscoverySettings,
    pub limits: ApiLimits,
}

impl<Listing, Permissions, Registry> ResponsesMcpDiscovery<Listing, Permissions, Registry> {
    #[must_use]
    pub const fn new(
        listing: Listing,
        permissions: Permissions,
        registry: Registry,
        settings: DiscoverySettings,
        limits: ApiLimits,
    ) -> Self {
        Self {
            listing,
            permissions,
            registry,
            settings,
            limits,
        }
    }
}

impl<Listing, Permissions, Registry> ResponsesMcpDiscovery<Listing, Permissions, Registry>
where
    Listing: McpToolListing,
    Permissions: ToolsetPermissionSource,
    Registry: McpServerRegistry,
{
    // _process_mcp_tools_without_openai_transform, with MCPRequestContext.resolve in front of it
    pub async fn discover(
        &self,
        input: &ResponsesMcpDiscoveryInput<Listing::Auth>,
    ) -> Result<
        ResponsesMcpDiscoveryResult<Listing::Auth>,
        ResponsesMcpDiscoveryError<Listing::Error>,
    > {
        check_input(&self.limits, input)?;
        let context = McpRequestContext::resolve(&input.request, &input.tools, &self.settings)?;
        if input.gateway_tools.is_empty() {
            return Ok(without_listing(context, input.permission_context.clone()));
        }
        let auth = context.user_api_key_auth.as_ref();
        let names = gateway_server_names(&input.gateway_tools);
        let mut resolved = resolve_servers(&self.listing, &self.registry, auth, &names).await;
        let (permissions, applied) = self.permission_stage(auth, input, &mut resolved).await;
        // toolset scope restricts through object_permission, so the name filter yields to it
        let filtered = resolved.toolset_ids.is_empty() && !resolved.mcp_servers.is_empty();
        let filter = filtered.then_some(resolved.mcp_servers.as_slice());
        let (fetched, allowed) = self
            .fetch_tools_and_allowed(auth, permissions.as_ref(), filter, &context)
            .await?;
        let (tools, tool_server_map, server_names) =
            selected_tools(input, &self.settings, &fetched, &allowed);
        Ok(ResponsesMcpDiscoveryResult {
            context,
            tools,
            tool_server_map,
            allowed_server_names: server_names,
            permission_context: permissions,
            permissions_applied: applied,
            diagnostics: resolved.diagnostics,
        })
    }

    async fn fetch_tools_and_allowed(
        &self,
        auth: Option<&Listing::Auth>,
        permissions: Option<&McpPermissionContext>,
        filter: Option<&[String]>,
        context: &McpRequestContext<Listing::Auth>,
    ) -> Result<(Vec<McpTool>, Vec<MCPServer>), ResponsesMcpDiscoveryError<Listing::Error>> {
        let listing = ToolListingRequest {
            auth,
            permissions,
            servers: filter,
            mcp_auth_header: context.headers.auth_header.as_ref(),
            mcp_server_auth_headers: context.headers.server_auth_headers.as_ref(),
            raw_headers: context.headers.raw_headers.as_ref(),
            litellm_trace_id: context.litellm_trace_id.as_deref(),
            request_tags: &context.request_tags,
            log_list_tools_to_spendlogs: true,
            list_tools_log_source: LIST_TOOLS_LOG_SOURCE,
        };
        let fetched = self
            .listing
            .list_tools(&listing)
            .await
            .map_err(ResponsesMcpDiscoveryError::Listing)?;
        let allowed_request = AllowedServersRequest {
            auth,
            permissions,
            servers: filter,
        };
        let allowed = self
            .listing
            .allowed_servers(&allowed_request)
            .await
            .map_err(ResponsesMcpDiscoveryError::AllowedServers)?;
        Ok((fetched, allowed))
    }

    // _apply_toolset_permissions runs once for every resolved toolset, and only for a principal
    async fn permission_stage(
        &self,
        auth: Option<&Listing::Auth>,
        input: &ResponsesMcpDiscoveryInput<Listing::Auth>,
        resolved: &mut ResolvedServers,
    ) -> (Option<McpPermissionContext>, bool) {
        if auth.is_none() {
            return (None, false);
        }
        if resolved.toolset_ids.is_empty() {
            return (input.permission_context.clone(), false);
        }
        let context = input.permission_context.clone().unwrap_or_default();
        let outcome = apply_toolset_permissions(
            &self.permissions,
            &resolved.toolset_ids,
            &resolved.mcp_servers,
            &context,
        )
        .await;
        resolved.diagnostics.extend(outcome.diagnostics);
        (outcome.context, outcome.applied)
    }

    // _process_mcp_tools_to_openai_format, whose default output is the responses tool shape
    pub async fn discover_to_openai(
        &self,
        input: &ResponsesMcpDiscoveryInput<Listing::Auth>,
    ) -> Result<OpenAiDiscoveryResult<Listing::Auth>, ResponsesMcpDiscoveryError<Listing::Error>>
    {
        let discovery = self.discover(input).await?;
        let openai_tools: Vec<McpOpenAiTool> =
            transform_mcp_tools(&discovery.tools, ToolTargetFormat::Responses);
        Ok(OpenAiDiscoveryResult {
            discovery,
            openai_tools,
        })
    }
}

// no gateway tool means no fetch, no filter and no dedupe, so the input permission view is unchanged
const fn without_listing<Auth>(
    context: McpRequestContext<Auth>,
    permissions: Option<McpPermissionContext>,
) -> ResponsesMcpDiscoveryResult<Auth> {
    ResponsesMcpDiscoveryResult {
        context,
        tools: Vec::new(),
        tool_server_map: BTreeMap::new(),
        allowed_server_names: Vec::new(),
        permission_context: permissions,
        permissions_applied: false,
        diagnostics: Vec::new(),
    }
}

fn selected_tools<Auth>(
    input: &ResponsesMcpDiscoveryInput<Auth>,
    settings: &DiscoverySettings,
    fetched: &[McpTool],
    allowed: &[MCPServer],
) -> (Vec<McpTool>, BTreeMap<String, String>, Vec<String>) {
    let server_names: Vec<String> = allowed.iter().map(server_display_name).collect();
    let separator = &settings.tags.separator;
    let filtered = filter_by_allowed_tools(fetched, &input.gateway_tools, separator);
    let (deduplicated, tool_server_map) =
        deduplicate_mcp_tools(&filtered, &server_names, separator);
    (deduplicated, tool_server_map, server_names)
}

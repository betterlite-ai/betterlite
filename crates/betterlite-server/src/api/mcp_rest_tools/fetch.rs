use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::oauth_token_resolution::ports::PrefetchedCredentials;
use betterlite_mcp::rest_access::headers::server_auth_header;
use betterlite_mcp::rest_access::user_tokens::user_oauth_extra_headers;
use betterlite_mcp::server_record::MCPServer;

use crate::mcp::catalog_guard::types::MCPTool;

use super::enrich;
use super::error::ToolListError;
use super::facts::{CallerFacts, RequestFacts};
use super::ports::{ServerToolsRequest, ToolListDeps, ToolListPorts};
use super::types::ToolResponseObject;

pub struct ToolFetchContext<'context> {
    pub facts: &'context RequestFacts,
    pub auth: &'context UserAPIKeyAuth,
    pub caller: &'context CallerFacts,
    pub apply_filters: bool,
    pub guardrails: bool,
    pub prefetched: Option<&'context PrefetchedCredentials>,
}

pub async fn fetch_raw_tools<P>(
    ports: &P,
    context: &ToolFetchContext<'_>,
    server: &MCPServer,
) -> Result<Vec<MCPTool>, ToolListError>
where
    P: ToolListDeps,
{
    let mcp_auth_header = context
        .facts
        .mcp
        .mcp_auth_header
        .as_ref()
        .map(secrecy::ExposeSecret::expose_secret);
    let server_auth = server_auth_header(
        server,
        Some(&context.facts.mcp.server_auth_headers),
        mcp_auth_header,
    );
    let extra_headers = user_oauth_extra_headers(
        ports,
        server,
        context.caller.user_id.as_deref(),
        context.prefetched,
    )
    .await;
    let request = ServerToolsRequest {
        root: context.facts.root.as_deref(),
        server,
        server_auth_header: server_auth,
        extra_headers,
        raw_headers: &context.facts.plain_headers,
        client_ip: context.facts.client_ip.as_deref(),
        user_auth: Some(context.auth),
        guardrails: context.guardrails,
    };
    ports
        .list_server_tools(request)
        .await
        .map_err(ToolListError::Fetch)
}

pub async fn fetch_server_tools<P>(
    ports: &P,
    context: &ToolFetchContext<'_>,
    server: &MCPServer,
) -> Result<Vec<ToolResponseObject>, ToolListError>
where
    P: ToolListDeps,
{
    let fetched = fetch_raw_tools(ports, context, server).await?;
    let permitted = permitted_tools(ports, context, server, fetched).await?;
    enrich::enrich_tools(&permitted, server)
}

async fn permitted_tools<P>(
    ports: &P,
    context: &ToolFetchContext<'_>,
    server: &MCPServer,
    tools: Vec<MCPTool>,
) -> Result<Vec<MCPTool>, ToolListError>
where
    P: ToolListPorts,
{
    if !context.apply_filters {
        return Ok(tools);
    }
    let allowed = ports.filter_allowed_tools(tools, server);
    ports
        .filter_key_permissions(allowed, &server.fields.server_id, context.auth)
        .await
        .map_err(ToolListError::Filter)
}

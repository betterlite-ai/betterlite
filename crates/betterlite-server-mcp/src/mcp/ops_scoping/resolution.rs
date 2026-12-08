use super::filter_servers;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::allowed_union::{
    GrantSource, ServerUnion, ToolsetCache, UnionError, UnionReads,
};
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::ServerRegistry;
// ast-grep-ignore: no-long-names - B10145 owns the existing registry function name
use betterlite_mcp::registry_ip_filter::filter_server_ids_by_ip_with_info as filter_ip;
use betterlite_mcp::server_oauth::flow::flow_for_request;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use std::error::Error;
use std::future::Future;

pub struct ScopeRequest<'request> {
    pub names: Option<&'request [String]>,
    pub client_ip: Option<&'request str>,
    pub policy: &'request PrefixPolicy,
}

#[derive(Debug, thiserror::Error)]
pub enum ScopeError {
    #[error("MCP server permissions could not be resolved")]
    Permissions(#[from] UnionError),
}

pub async fn allowed_servers<Reads, Grants, Cache, Lookup, Pending, Failure>(
    union: &ServerUnion<'_, Reads, Grants, Cache>,
    auth: Option<&UserAPIKeyAuth>,
    request: &ScopeRequest<'_>,
    groups: Lookup,
) -> Result<Vec<MCPServer>, ScopeError>
where
    Reads: UnionReads,
    Grants: GrantSource,
    Cache: ToolsetCache,
    Lookup: Fn(String) -> Pending,
    Pending: Future<Output = Result<Vec<String>, Failure>>,
    Failure: Error,
{
    let ids = union.allowed_servers(auth, None).await?;
    let records = reachable_servers(union.registry, &ids, request.client_ip);
    Ok(filter_servers(request.names, records, request.policy, groups).await)
}

#[must_use]
pub fn reachable_servers(
    registry: &ServerRegistry,
    ids: &[String],
    client_ip: Option<&str>,
) -> Vec<MCPServer> {
    let filtered = filter_ip(registry, ids, client_ip);
    filtered
        .server_ids
        .iter()
        .filter_map(|id| registry.server_by_id(id, client_ip))
        .map(|server| flow_for_request(server).into_owned())
        .collect()
}

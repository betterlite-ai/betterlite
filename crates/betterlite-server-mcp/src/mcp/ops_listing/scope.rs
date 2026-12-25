use super::Request;
use crate::mcp::ops_scoping::denial::{Denial, denied_access};
use crate::mcp::ops_scoping::resolution::{ScopeRequest, allowed_servers};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::allowed_union::{GrantSource, ServerUnion, ToolsetCache, UnionReads};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use std::error::Error;
use std::future::Future;

pub trait Scope: Sync {
    type Error: Error + Send + Sync + 'static;
    fn servers(
        &self,
        request: &Request<'_>,
    ) -> impl Future<Output = Result<Vec<MCPServer>, Denial>> + Send;
    fn tools(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<Option<Vec<String>>, Self::Error>> + Send;
}

pub struct ScopedAccess<
    'call,
    Reads: UnionReads,
    Grants: GrantSource,
    Cache: ToolsetCache,
    Groups,
    Permissions,
> {
    pub union: &'call ServerUnion<'call, Reads, Grants, Cache>,
    pub groups: Groups,
    pub permissions: Permissions,
    pub prefixes: &'call PrefixPolicy,
    pub agent_id: Option<&'call str>,
    pub without_agent: Option<&'call UserAPIKeyAuth>,
}

impl<Reads, Grants, Cache, Groups, GroupPending, Permissions, PermissionPending, Failure> Scope
    for ScopedAccess<'_, Reads, Grants, Cache, Groups, Permissions>
where
    Reads: UnionReads,
    Grants: GrantSource,
    Cache: ToolsetCache,
    Groups: Fn(String) -> GroupPending + Sync,
    GroupPending: Future<Output = Result<Vec<String>, Failure>> + Send,
    Permissions: Fn(String, Option<UserAPIKeyAuth>) -> PermissionPending + Sync,
    PermissionPending: Future<Output = Result<Option<Vec<String>>, Failure>> + Send,
    Failure: Error + Send + Sync + 'static,
{
    type Error = Failure;
    async fn servers(&self, request: &Request<'_>) -> Result<Vec<MCPServer>, Denial> {
        let scope = ScopeRequest {
            names: request.names,
            client_ip: request.client_ip,
            policy: self.prefixes,
        };
        let servers =
            allowed_servers(self.union, request.headers.auth, &scope, &self.groups).await?;
        if let Some(names) = request.names
            && !names.is_empty()
            && servers.is_empty()
        {
            let probe = allowed_servers(self.union, self.without_agent, &scope, &self.groups);
            return Err(denied_access(names, self.agent_id, probe, self.prefixes).await);
        }
        Ok(servers)
    }
    async fn tools(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Option<Vec<String>>, Failure> {
        (self.permissions)(server.fields.server_id.clone(), auth.cloned()).await
    }
}

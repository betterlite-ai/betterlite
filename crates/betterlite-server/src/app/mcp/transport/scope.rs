use super::Ports;
use crate::app::mcp::identity::access::registry::union;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::access_group_servers::servers_from_access_groups;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::{rest_access::error::RestAccessError, server_record::MCPServer};
use betterlite_server_mcp::mcp::{
    ops_gateway::backend::ScopedCall,
    ops_listing::{Request, scope::Scope},
    ops_scoping::{
        denial::{Denial, denied_access},
        filter_servers,
        resolution::{ScopeError, reachable_servers},
    },
};
use futures_util::FutureExt as _;
use std::collections::BTreeSet;

pub(in crate::app::mcp) struct LiveScope<'a>(pub(in crate::app::mcp) &'a Ports);

impl LiveScope<'_> {
    pub(in crate::app::mcp) async fn denial(&self, call: &ScopedCall<'_>) -> Denial {
        let names = call.names.unwrap_or_default();
        let policy = &self.0.mcp.core.registry.prefixes;
        denied_access(names, None, self.resolve(call), policy).await
    }

    pub(in crate::app::mcp) async fn resolve(
        &self,
        call: &ScopedCall<'_>,
    ) -> Result<Vec<MCPServer>, ScopeError> {
        let registry = &self.0.mcp.core.registry;
        // Pin the network policy with the grants, but never wait for a nested read behind a writer.
        let (data, eligible): (_, BTreeSet<_>) = loop {
            let live = registry.servers.read().await;
            if let Some(snapshot) = self.0.sources.snapshot().now_or_never() {
                let reachable = live.filtered_registry(call.client_ip);
                break (snapshot?, reachable.into_iter().map(|(id, _)| id).collect());
            }
        };
        let models = data.models();
        let view = data.view(&models);
        let grants = union(&view);
        let mut ids = Box::pin(grants.allowed_servers(call.auth, None)).await?;
        ids.retain(|id| eligible.contains(id));
        let servers = reachable_servers(grants.registry, &ids, None);
        let rows = self.0.group_rows();
        let selected = filter_servers(call.names, servers, &registry.prefixes, |group| async {
            servers_from_access_groups(&registry.servers, rows.as_ref(), &[group], false).await
        })
        .await;
        Ok(selected)
    }
}
impl Scope for LiveScope<'_> {
    type Error = RestAccessError;

    async fn servers(&self, request: &Request<'_>) -> Result<Vec<MCPServer>, Denial> {
        let call = ScopedCall {
            auth: request.headers.auth,
            names: request.names,
            client_ip: request.client_ip,
        };
        match (call.names, self.resolve(&call).await?) {
            (Some([_, ..]), servers) if servers.is_empty() => Err(self.denial(&call).await),
            (_, servers) => Ok(servers),
        }
    }

    async fn tools(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Option<Vec<String>>, Self::Error> {
        self.0.tools(server, auth).await
    }
}

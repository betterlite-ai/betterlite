use super::Ports;
use crate::app::mcp::identity::access::registry::union;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::access_group_servers::servers_from_access_groups;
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
        // The grant snapshot omits network settings. Read the live registry only after grant I/O.
        let data = self.0.sources.snapshot().await?;
        let models = data.models();
        let view = data.view(&models);
        let ids = Box::pin(union(&view).allowed_servers(call.auth, None)).await?;
        let registry = &self.0.mcp.core.registry;
        let servers = {
            let live = registry.servers.read().await;
            reachable_servers(&live, &ids, call.client_ip)
        };
        let store = self.0.group_rows();
        let rows = store.as_ref();
        Ok(filter_servers(
            call.names,
            servers,
            &registry.prefixes,
            |group| async move {
                servers_from_access_groups(&registry.servers, rows, &[group], false).await
            },
        )
        .await)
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

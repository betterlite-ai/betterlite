use super::Ports;
use crate::app::mcp::identity::{Callers, McpIdentity, access::View, access::registry::union};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::access::ServerAccess;
use betterlite_mcp::allowed_union::{GrantSource, ServerUnion, UnionError};
use betterlite_mcp::ceilings::user::UserCeilings as _;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_grants::GrantReads as _;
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
use betterlite_server_ops::server_registries::mcp::{McpRegistry, McpRegistryInputs};
use std::{collections::BTreeSet, sync::Arc};
use tokio::sync::RwLock;

pub(in crate::app::mcp) struct LiveScope<'ports>(pub(in crate::app::mcp) &'ports Ports);

fn snapshot_for(live: &ServerRegistry, ip: Option<&str>) -> (ServerRegistry, BTreeSet<String>) {
    let ids = live.filtered_registry(ip).into_iter().map(|(id, _)| id);
    let records = live.get_registry().into_iter().cloned().collect();
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    let servers = ServerRegistry::new(settings, records, Vec::new());
    (servers, ids.collect())
}

// The snapshot includes database servers. Querying their tags again could mix two policies.
struct SnapshotGrants<'view>(&'view View<'view>);
type Policy = (Arc<Callers>, BTreeSet<String>);
type Caller<'auth> = Option<&'auth UserAPIKeyAuth>;
impl GrantSource for SnapshotGrants<'_> {
    async fn managed_servers(&self, auth: Caller<'_>) -> Result<Vec<String>, UnionError> {
        Ok(self.access(auth).await?.server_ids)
    }
    async fn access(&self, auth: Caller<'_>) -> Result<ServerAccess, UnionError> {
        let mut access = self.0.session().access;
        access.grants.reads.server_rows = None;
        access.ceilings.reads.grants.reads.server_rows = None;
        let result = access.server_access(auth, false).await;
        result.map_err(|error| UnionError::Failed(error.to_string()))
    }
    async fn admin_unscoped(&self, auth: Caller<'_>) -> Result<bool, UnionError> {
        let mut ceilings = self.0.session().access.ceilings;
        ceilings.reads.grants.reads.server_rows = None;
        Ok(ceilings.admin_view_unscoped(auth).await)
    }
}
impl LiveScope<'_> {
    async fn snapshot(&self, ip: Option<&str>) -> Result<Policy, UnionError> {
        let state = &self.0.state;
        let mut core = self.0.mcp.core.clone();
        let live = core.registry.servers.read().await;
        let (snapshot, eligible) = snapshot_for(&live, ip);
        drop(live);
        // DbGrantReads uses the identity's registry for both key grants and ceilings.
        let mut registry = McpRegistry::new(McpRegistryInputs {
            config: &state.config,
            db: None,
            environment: &state.shared.environment,
            http: Arc::clone(&core.registry.parts.client),
            tasks: core.registry.parts.tasks.clone(),
        })
        .map_err(|error| UnionError::Failed(error.to_string()))?;
        registry.owners = Arc::clone(&core.registry.owners);
        registry.servers = Arc::new(RwLock::new(snapshot));
        core.registry = Arc::new(registry);
        let identity = McpIdentity::build(&core, &state.config, &state.shared);
        identity.gateway.bind(state);
        let built = identity.callers;
        let callers = built.map_err(|error| UnionError::Failed(error.to_string()))?;
        Ok((callers, eligible))
    }
    pub(in crate::app::mcp) async fn denial(&self, call: &ScopedCall<'_>) -> Denial {
        let names = call.names.unwrap_or_default();
        let policy = &self.0.mcp.core.registry.prefixes;
        denied_access(names, None, self.resolve(call), policy).await
    }
    pub(in crate::app::mcp) async fn resolve(
        &self,
        call: &ScopedCall<'_>,
    ) -> Result<Vec<MCPServer>, ScopeError> {
        let (callers, eligible) = self.snapshot(call.client_ip).await?;
        let data = callers.sources.snapshot().await?;
        let models = data.models();
        let view = data.view(&models);
        let base = union(&view);
        let grants = ServerUnion {
            settings: base.settings,
            registry: base.registry,
            reads: base.reads,
            grants: SnapshotGrants(&view),
            cache: base.cache,
        };
        let mut ids = Box::pin(grants.allowed_servers(call.auth, None)).await?;
        ids.retain(|id| eligible.contains(id));
        let servers = reachable_servers(grants.registry, &ids, None);
        let mut reads = view.session().access.grants.reads;
        reads.server_rows = None;
        let policy = &self.0.mcp.core.registry.prefixes;
        Ok(filter_servers(call.names, servers, policy, |group| async {
            reads.servers_from_access_groups(&[group], false).await
        })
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
        auth: Caller<'_>,
    ) -> Result<Option<Vec<String>>, Self::Error> {
        self.0.tools(server, auth).await
    }
}

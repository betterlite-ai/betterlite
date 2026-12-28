use super::tokens::{Database, database, rows};
use super::{Ports, access, execution::byok};
use crate::app::mcp::identity::access::registry::union;
use async_trait::async_trait;
use betterlite_auth::{admitted_key::key_identity, resolved_key::auth::UserAPIKeyAuth as Auth};
use betterlite_db::oauth_token_resolution::ports::PrefetchedCredentials;
use betterlite_mcp::access_group_servers::servers_from_access_groups;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::rest_access::user_tokens::UserTokenReads as _;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::ops_auth::HeaderInput;
use betterlite_server_mcp::mcp::ops_execution::warm_up::ToolWarmUp;
use betterlite_server_mcp::mcp::ops_gateway::backend::{ListingCall, ScopedCall};
use betterlite_server_mcp::mcp::ops_listing::Operations;
use betterlite_server_mcp::mcp::ops_listing::Request;
use betterlite_server_mcp::mcp::ops_listing::backend::{Backend, Native};
use betterlite_server_mcp::mcp::ops_listing::credentials::{Credentials, StoredCredentials};
use betterlite_server_mcp::mcp::ops_listing::logging::Disabled;
use betterlite_server_mcp::mcp::ops_listing::scope::Scope;
use betterlite_server_mcp::mcp::ops_scoping::denial::{Denial, denied_access};
use betterlite_server_mcp::mcp::ops_scoping::resolution::{
    ScopeError, ScopeRequest, allowed_servers,
};
use betterlite_server_mcp::mcp::tool_listing::catalog::CatalogLogging;
pub(super) async fn scope(
    ports: &Ports,
    call: ScopedCall<'_>,
) -> Result<Vec<MCPServer>, ScopeError> {
    let snapshot = ports.sources.snapshot().await?;
    let models = snapshot.models();
    let view = snapshot.view(&models);
    let registry = &ports.mcp.core.registry;
    let input = ScopeRequest {
        names: call.names,
        client_ip: call.client_ip,
        policy: &registry.prefixes,
    };
    let store = rows(ports)
        .inspect_err(|error| tracing::warn!(%error))
        .ok()
        .flatten();
    let groups = |group| {
        let db = store.as_ref();
        async move { servers_from_access_groups(&registry.servers, db, &[group], false).await }
    };
    Box::pin(allowed_servers(&union(&view), call.auth, &input, groups)).await
}
pub(super) async fn denial(ports: &Ports, call: ScopedCall<'_>) -> Denial {
    let names = call.names.unwrap_or_default();
    denied_access(
        names,
        None,
        scope(ports, call),
        &ports.mcp.core.registry.prefixes,
    )
    .await
}
impl Scope for &Ports {
    type Error = RestAccessError;
    async fn servers(&self, r: &Request<'_>) -> Result<Vec<MCPServer>, Denial> {
        let call = || ScopedCall {
            auth: r.headers.auth,
            names: r.names,
            client_ip: r.client_ip,
        };
        let servers = scope(self, call()).await?;
        if servers.is_empty() && r.names.is_some_and(|names| !names.is_empty()) {
            return Err(denial(self, call()).await);
        }
        Ok(servers)
    }
    async fn tools(
        &self,
        server: &MCPServer,
        auth: Option<&Auth>,
    ) -> Result<Option<Vec<String>>, Self::Error> {
        let Some(key) = auth else { return Ok(None) };
        access::permissions(self, &server.fields.server_id, key).await
    }
}
pub(super) fn request<'a>(ports: &'a Ports, call: ListingCall<'a>) -> Request<'a> {
    Request {
        headers: call.headers,
        names: call.names,
        client_ip: call.client_ip,
        root_path: &ports.upstream.clients.settings.scalar_root_path,
        proxy_mode: call.proxy_mode,
    }
}
pub(super) fn catalog<'a>(
    ports: &'a Ports,
    db: Option<&'a Database<'a>>,
    logging: Option<&'a dyn CatalogLogging>,
) -> Operations<impl Backend + 'a, impl Credentials + 'a, &'a Ports, Disabled> {
    let registry = &ports.mcp.core.registry;
    let resolve = move |server: MCPServer,
                        auth: Option<Auth>,
                        mut tokens: PrefetchedCredentials| async move {
        let user = key_identity(auth.as_ref()?).user_id?;
        let token = tokens.remove(&server.fields.server_id);
        ports
            .valid_token(user, &server, token)
            .await
            .ok()??
            .access_token
    };
    let credentials = StoredCredentials {
        rows: db.map(|source| source.rows),
        cipher: &registry.parts.cipher,
        byok: byok(ports, db, &ports.upstream.clients.settings.scalar_root_path),
        resolve,
    };
    let source = Native {
        tools: &ports.upstream.listing,
        discovery: &ports.discovery,
        logging,
    };
    Operations {
        source,
        credentials,
        access: ports,
        log: Disabled,
        prefixes: registry.prefixes.clone(),
        timeout: ports.upstream.listing.timeout,
    }
}
#[async_trait]
impl ToolWarmUp for &Ports {
    async fn list_before_call(
        &self,
        server: &MCPServer,
        name: &str,
        allowed: &[MCPServer],
        h: &HeaderInput<'_>,
    ) {
        let request = Request {
            headers: HeaderInput {
                scope: h.scope,
                per_server: h.per_server,
                fallback: h.fallback,
                oauth: h.oauth,
                raw: h.raw,
                auth: h.auth,
            },
            names: None,
            client_ip: None,
            root_path: &self.upstream.clients.settings.scalar_root_path,
            proxy_mode: false,
        };
        let store = rows(self)
            .inspect_err(|error| tracing::warn!(%error))
            .ok()
            .flatten();
        let db = database(self, store.as_ref());
        Box::pin(catalog(self, db.as_ref(), None).warm_up(Some(server), name, allowed, &request))
            .await;
    }
}

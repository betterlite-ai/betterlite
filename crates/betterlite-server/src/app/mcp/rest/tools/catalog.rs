use super::tokens::{Database, rows};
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
use betterlite_server_mcp::mcp::ops_listing::backend::{Backend, Native};
use betterlite_server_mcp::mcp::ops_listing::credentials::{Credentials, StoredCredentials};
use betterlite_server_mcp::mcp::ops_listing::logging::Disabled;
use betterlite_server_mcp::mcp::ops_listing::scope::Scope;
use betterlite_server_mcp::mcp::ops_listing::{Operations, Request};
use betterlite_server_mcp::mcp::ops_scoping::denial::{Denial, denied_access};
use betterlite_server_mcp::mcp::ops_scoping::resolution::{
    ScopeError as Error, ScopeRequest, allowed_servers,
};
use betterlite_server_mcp::mcp::tool_listing::catalog::CatalogLogging;
pub(super) async fn scope(ports: &Ports, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, Error> {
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
    let db = store.as_ref();
    Box::pin(allowed_servers(&union(&view), call.auth, &input, |group| async move {
        servers_from_access_groups(&registry.servers, db, &[group], false).await
    }))
    .await
}
pub(super) async fn denial(ports: &Ports, call: ScopedCall<'_>) -> Denial {
    let names = call.names.unwrap_or_default();
    let policy = &ports.mcp.core.registry.prefixes;
    denied_access(names, None, scope(ports, call), policy).await
}
impl Scope for &Ports {
    type Error = RestAccessError;
    async fn servers(&self, request: &Request<'_>) -> Result<Vec<MCPServer>, Denial> {
        let call = || ScopedCall {
            auth: request.headers.auth,
            names: request.names,
            client_ip: request.client_ip,
        };
        let servers = scope(self, call()).await?;
        if servers.is_empty() && request.names.is_some_and(|names| !names.is_empty()) {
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
pub(super) fn request<'call>(root_path: &'call str, call: ListingCall<'call>) -> Request<'call> {
    Request {
        headers: call.headers,
        names: call.names,
        client_ip: call.client_ip,
        root_path,
        proxy_mode: call.proxy_mode,
    }
}
pub(super) fn catalog<'request>(
    ports: &'request Ports,
    db: Option<&'request Database<'request>>,
    logging: Option<&'request dyn CatalogLogging>,
    root: &'request str,
) -> Operations<impl Backend + 'request, impl Credentials + 'request, &'request Ports, Disabled> {
    let registry = &ports.mcp.core.registry;
    let credentials = StoredCredentials {
        rows: db.map(|source| source.rows),
        cipher: &registry.parts.cipher,
        byok: byok(ports, db, root),
        resolve: move |server: MCPServer, auth: Option<Auth>, mut tokens: PrefetchedCredentials| async move {
            let user = key_identity(auth.as_ref()?).user_id?;
            let token = tokens.remove(&server.fields.server_id);
            let stored = ports.valid_token(user, &server, token).await.ok()??;
            stored.access_token
        },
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
use super::guard::{Guard, catalog_log};
use secrecy::ExposeSecret as _;
use std::sync::Arc;

pub(super) struct WarmUp<'call> {
    pub ports: &'call Ports,
    pub root: &'call str,
    pub client_ip: Option<&'call str>,
}
#[async_trait]
impl ToolWarmUp for WarmUp<'_> {
    async fn list_before_call(
        &self,
        server: &MCPServer,
        tool_name: &str,
        allowed: &[MCPServer],
        headers: &HeaderInput<'_>,
    ) {
        let request = Request {
            headers: HeaderInput { ..*headers },
            names: None,
            client_ip: self.client_ip,
            root_path: self.root,
            proxy_mode: false,
        };
        let ports = self.ports;
        let store = rows(ports)
            .inspect_err(|error| tracing::warn!(%error))
            .ok()
            .flatten();
        let cipher = &ports.mcp.core.registry.parts.cipher;
        let db = store.as_ref().map(|rows| Database { rows, cipher });
        let guard = Guard(Arc::clone(&ports.hooks), headers.auth);
        let scan = ports.scan().await;
        let raw = headers
            .raw
            .iter()
            .map(|(key, value)| (key.clone(), value.expose_secret().to_owned()))
            .collect();
        let logging = catalog_log(ports, &guard, &raw, &scan);
        let ops = catalog(ports, db.as_ref(), Some(&logging), self.root);
        Box::pin(ops.warm_up(Some(server), tool_name, allowed, &request)).await;
    }
}

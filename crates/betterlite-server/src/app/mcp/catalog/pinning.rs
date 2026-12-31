mod credentials;
mod tests;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, OriginalUri};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth as Auth;
use betterlite_db::mcp_stored_contracts::PinnedMCPTool;
use betterlite_db::mcp_user_credentials::types::OAuthCredentialPayload as Payload;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::registry_reload::ports::ToolListError as ListFailure;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::acting::{ActingPorts, ToolsetRef};
use betterlite_mcp::rest_access::allowed::AccessContexts;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::rest_access::user_tokens::UserTokenReads;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::catalog_guard::{guard::GuardrailHook, types::MCPTool};
use betterlite_server_mcp::mcp::submission_review::CatalogFetchError;
use betterlite_server_mcp::mcp::tool_listing::ListingRequest;
use betterlite_server_mcp::mcp::tool_listing::error::{Failure, map_failure};
use betterlite_server_mcp::mcp::upstream_auth::Headers;
use betterlite_server_mcp::mcp::upstream_client::Caller;
use secrecy::SecretString;

use super::Catalog;
use crate::api::mcp_rest_tools::ToolListState;
use crate::api::mcp_rest_tools::catalog::fetch_pinnable_tool_catalog;
use crate::api::mcp_rest_tools::error::{ToolFetchError, ToolFilterError, ToolListError};
use crate::api::mcp_rest_tools::flow::ToolListRequest;
use crate::api::mcp_rest_tools::ports::{
    ListFault, OutcomeWire, ServerOutcome, ServerToolsRequest, ToolListPorts,
};
use crate::api::mcp_rest_tools::types::VirtualToolDefinition;
use crate::app::mcp::rest::tools::{Ports, list_state};
use crate::request_host::RequestHost;

pub(super) struct Pinning {
    inner: Arc<Ports>,
    auth: Option<AuthValue>,
    raw: Vec<(String, SecretString)>,
    forwarded_names: Vec<String>,
}

pub(super) async fn pin_state<'call>(
    catalog: &Catalog,
    server: &MCPServer,
    auth: &'call Auth,
    headers: &HeaderMap,
) -> Result<ToolListState<Pinning, impl GuardrailHook + Send + Sync + 'call>, CatalogFetchError> {
    let ports = catalog
        .tools
        .as_ref()
        .ok_or_else(|| CatalogFetchError::Failed {
            source: ListFailure::Failed("MCP discovery unavailable".to_owned()),
        })?;
    let mut scan = ports.scan().await;
    // A reload between lookup and scanning can change which credentials the selected server forwards.
    scan.upstream_credential_names
        .extend(server.fields.extra_headers.iter().flatten().cloned());
    let base = list_state(Arc::clone(ports), Some(auth));
    let shared = &scan.client_side_auth_header_name;
    let credential = credentials::resolve(catalog, server, auth, headers, shared).await?;
    let pinning = Pinning {
        inner: base.ports,
        forwarded_names: credentials::forwarded_names(server, &scan, credential.as_ref()),
        raw: credentials::raw(headers),
        auth: credential,
    };
    Ok(ToolListState {
        ports: Arc::new(pinning),
        hook: base.hook,
        registry: base.registry,
        network: base.network,
        server_prefix: base.server_prefix,
        catalog_prefix: base.catalog_prefix,
        scan,
    })
}

pub(super) async fn fetch<H: GuardrailHook + Send + Sync>(
    state: &ToolListState<Pinning, H>,
    server: &MCPServer,
    request: &Parts,
    auth: &Auth,
) -> Result<BTreeMap<String, PinnedMCPTool>, ToolListError> {
    let base_url = RequestHost::read(&request.uri, &request.headers).base_url("");
    let peer = request
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_string());
    let pairs: Vec<_> = request
        .headers
        .iter()
        .filter(|(name, _)| credentials::metadata(name.as_str(), &state.scan))
        .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()))
        .collect();
    let input = ToolListRequest {
        extensions: Some(&request.extensions),
        query: request.uri.query(),
        header_pairs: &pairs,
        peer: peer.as_deref(),
        base_url: Some(&base_url),
        request_path: request.uri.path(),
        original_path: request
            .extensions
            .get::<OriginalUri>()
            .map(|uri| uri.0.path()),
    };
    Box::pin(fetch_pinnable_tool_catalog(state, server, input, auth)).await
}

// Only list_server_tools needs pin-specific handling. Keep the other operations on the shared ports.
macro_rules! forward {
    (async $name:ident($($arg:ident: $ty:ty),*) -> $result:ty) => {
        async fn $name(&self, $($arg: $ty),*) -> $result {
            self.inner.$name($($arg),*).await
        }
    };
    ($name:ident($($arg:ident: $ty:ty),*) -> $result:ty) => {
        fn $name(&self, $($arg: $ty),*) -> $result {
            self.inner.$name($($arg),*)
        }
    };
}

impl ActingPorts for Pinning {
    forward!(async acting_user_auth(auth: &Auth) -> Result<Auth, RestAccessError>);
    forward!(async toolset_by_name(name: &str) -> Result<Option<ToolsetRef>, RestAccessError>);
    forward!(async apply_toolset_scope(auth: &Auth, toolset_id: &str) -> Result<Auth, RestAccessError>);
}

impl AccessContexts for Pinning {
    forward!(async contexts(auth: &Auth) -> Result<Vec<Auth>, RestAccessError>);
    forward!(async allowed_servers(context: &Auth) -> Result<Vec<String>, RestAccessError>);
}

impl UserTokenReads for Pinning {
    forward!(async stored_credential(user_id: &str, server_id: &str) -> Result<Option<Payload>, RestAccessError>);
    forward!(async user_credentials(user_id: &str) -> Result<Vec<(String, Payload)>, RestAccessError>);
    forward!(async valid_token(user_id: &str, server: &MCPServer, credential: Option<Payload>) -> Result<Option<Payload>, RestAccessError>);
}

impl Pinning {
    fn forwarded(&self) -> Headers {
        self.forwarded_names
            .iter()
            .filter_map(|name| {
                let (_, secret) = self
                    .raw
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))?;
                Some((name.clone(), secret.clone()))
            })
            .collect()
    }
}

impl ToolListPorts for Pinning {
    async fn list_server_tools(
        &self,
        request: ServerToolsRequest<'_>,
    ) -> Result<Vec<MCPTool>, ToolFetchError> {
        let listing = &self.inner.upstream.listing;
        let server = request.server;
        // B4727 supplies stored OAuth here. Merge only at the secret-typed listing boundary.
        let oauth = request.extra_headers.into_iter().flatten();
        let mut extra_headers = self.forwarded();
        extra_headers.extend(oauth.map(|(key, value)| (key, SecretString::from(value))));
        let input = ListingRequest {
            mcp_auth_header: self.auth.as_ref(),
            extra_headers,
            add_prefix: false,
            caller: Caller {
                auth: request.user_auth,
                raw_headers: &self.raw,
                client_ip: request.client_ip,
                root_path: request
                    .root
                    .unwrap_or(&listing.clients.settings.scalar_root_path),
            },
            logging: None,
            oauth2_headers: None,
        };
        let mut context = McpContext::default();
        let tools = Box::pin(listing.server_tools(server, &input, &mut context)).await?;
        let decoded = serde_json::to_vec(&tools).and_then(|bytes| serde_json::from_slice(&bytes));
        Ok(decoded
            .map_err(|error| map_failure(Failure::Json(error), &server.fields.name, false))?)
    }

    forward!(filter_allowed_tools(tools: Vec<MCPTool>, server: &MCPServer) -> Vec<MCPTool>);
    forward!(async filter_key_permissions(tools: Vec<MCPTool>, server_id: &str, auth: &Auth) -> Result<Vec<MCPTool>, ToolFilterError>);
    forward!(classify_list_failure(error: &ToolFetchError) -> ListFault);
    forward!(list_fault_http_status(fault: &ListFault) -> u16);
    forward!(outcome_wire_value(outcome: &ServerOutcome) -> OutcomeWire);
    forward!(aggregate_server_key(server: &MCPServer) -> String);
    forward!(async reject_client(headers: &RawHeaders, auth: &Auth) -> Result<(), RestAccessError>);
    forward!(virtual_tool_definitions() -> Vec<VirtualToolDefinition>);
}

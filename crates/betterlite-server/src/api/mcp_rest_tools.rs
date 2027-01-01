pub mod aggregate;
pub mod catalog;
pub mod enrich;
pub mod error;
pub mod facts;
pub mod fetch;
pub mod flow;
pub mod ports;
pub mod reply;
pub mod single;
pub mod types;

mod tests;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Extension, OriginalUri, Request, State};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::request_headers::client_headers::MCP_AUTH_HEADER;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy as ServerPrefixPolicy;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::mcp::catalog_guard::guard::GuardrailHook;
use crate::mcp::catalog_guard::prefix::PrefixPolicy as CatalogPrefixPolicy;
use crate::request_host::RequestHost;

use self::flow::{ToolListRequest, respond};
use self::ports::ToolListDeps;

pub const TOOLS_LIST_PATH: &str = "/mcp-rest/tools/list";

pub struct ToolListState<P, H> {
    pub ports: Arc<P>,
    pub hook: Arc<H>,
    pub registry: SharedRegistry,
    pub network: TrustedNetworkSettings,
    pub server_prefix: ServerPrefixPolicy,
    pub catalog_prefix: CatalogPrefixPolicy,
    pub scan: ScanSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanSettings {
    pub identity_header_names: Vec<String>,
    pub custom_key_header_name: Option<String>,
    pub client_side_auth_header_name: String,
    pub upstream_credential_names: Vec<String>,
}

impl Default for ScanSettings {
    fn default() -> Self {
        Self {
            identity_header_names: Vec::new(),
            custom_key_header_name: None,
            client_side_auth_header_name: MCP_AUTH_HEADER.to_owned(),
            upstream_credential_names: Vec::new(),
        }
    }
}

pub fn mount<P, H>(state: ToolListState<P, H>) -> Router
where
    P: ToolListDeps + 'static,
    H: GuardrailHook + Send + Sync + 'static,
{
    Router::new()
        .route(TOOLS_LIST_PATH, get(handler::<P, H>))
        .with_state(Arc::new(state))
}

async fn handler<P, H>(
    State(state): State<Arc<ToolListState<P, H>>>,
    context: Option<Extension<AuthContext>>,
    OriginalUri(original): OriginalUri,
    request: Request,
) -> Response
where
    P: ToolListDeps,
    H: GuardrailHook + Send + Sync,
{
    let (parts, _body) = request.into_parts();
    let base_url = RequestHost::read(&parts.uri, &parts.headers).base_url("");
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_string());
    let pairs: Vec<(&[u8], &[u8])> = parts
        .headers
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()))
        .collect();
    let Some(key) = context.and_then(|Extension(identity)| identity.principal.source_key.0) else {
        return unauthenticated();
    };
    let list_request = ToolListRequest {
        extensions: Some(&parts.extensions),
        query: parts.uri.query(),
        header_pairs: &pairs,
        peer: peer.as_deref(),
        base_url: Some(base_url.as_str()),
        request_path: parts.uri.path(),
        original_path: Some(original.path()),
    };
    respond(&state, &key, list_request).await.into_response()
}

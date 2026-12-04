pub mod discovery;
pub mod flows_impl;
pub mod jwks_route;
pub mod token_routes;

pub(crate) mod tests;

use self::discovery::openid::openid_configuration;
use self::token_routes::introspect::introspect_endpoint;
use self::token_routes::revoke::revoke_endpoint;
use self::token_routes::token::token_endpoint;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::request::Parts;
use axum::routing::{get, post};
use betterlite_auth::trusted_network::request::{NetworkRequest, get_mcp_client_ip};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_guardrails::mcp_jwt_signer::jwks_document::JwksDocument;
use betterlite_mcp::gateway_dcr::ports::{MintProxyCredential, ReloadUser};
use betterlite_mcp::gateway_dcr::single_use::{ClaimBackend, SingleUseGuard};
use betterlite_mcp::gateway_dcr::subject_token::ExchangeSubjectToken;
use betterlite_mcp::gateway_token::support::SessionEntropy;
use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;

use crate::failure_hook::ports::Clock;
use crate::mcp::oauth_routes::ports::{OauthFlows, RequestParts, RouteAuth};
use crate::mcp::oauth_routes::wire::header_text;

pub const AUTHORIZATION_SERVER_PATH: &str = "/.well-known/oauth-authorization-server";

// The signer as openid_configuration and jwks_json read it, so a signer added after startup shows up.
pub trait JwtSigner: Send + Sync {
    fn jwks(&self) -> Option<JwksDocument>;

    fn jwks_max_age(&self) -> u32;
}

pub type SharedRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth> =
    Arc<OauthRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>>;

// clippy's type_complexity threshold rejects the nested SharedRoot<...> spelled out in a handler signature
pub(crate) type RootState<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth> =
    State<SharedRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>>;

// Everything the root OAuth endpoints read, injected by the wiring task so nothing is global.
pub struct OauthRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth> {
    pub registry: SharedRegistry,
    pub master_key: Option<SecretString>,
    pub signing: SigningConfig,
    pub trusted_network: Arc<TrustedNetworkSettings>,
    pub seal_cipher: Arc<dyn SealCipher + Send + Sync>,
    pub cipher: DbCipher,
    pub guard: SingleUseGuard<Guard>,
    pub flows: Flows,
    pub signer: Signer,
    pub route_auth: Auth,
    pub reload_user: Reload,
    pub mint_proxy_credential: Mint,
    pub subject_tokens: Subject,
    pub exchange_context: Context,
    pub entropy: Arc<dyn SessionEntropy>,
    pub clock: Arc<dyn Clock>,
    pub well_known_suffix: String,
}

#[rustfmt::skip]
impl<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth> OauthRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>
where
    Flows: OauthFlows + 'static,
    Signer: JwtSigner + 'static,
    Guard: ClaimBackend + 'static,
    Reload: ReloadUser + 'static,
    Mint: MintProxyCredential + 'static,
    Subject: ExchangeSubjectToken<Context> + Send + Sync + 'static,
    Context: Send + Sync + 'static,
    Auth: RouteAuth + 'static,
{
    pub fn router(self) -> Router {
        let suffix = self.well_known_suffix.as_str();
        let named = format!("{AUTHORIZATION_SERVER_PATH}{suffix}/{{mcp_server_name}}");
        let standard = format!("{AUTHORIZATION_SERVER_PATH}{suffix}/mcp/{{mcp_server_name}}");
        let legacy = format!("{AUTHORIZATION_SERVER_PATH}{suffix}/{{mcp_server_name}}/mcp");
        Router::new()
            .route(token_routes::TOKEN_PATH, post(token_endpoint::<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>))
            .route(token_routes::NAMED_TOKEN_PATH, post(token_endpoint::<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>))
            .route(token_routes::REVOKE_PATH, post(revoke_endpoint::<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>))
            .route(token_routes::INTROSPECT_PATH, post(introspect_endpoint::<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>))
            .route(&named, get(discovery::authorization_server_document::<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>).layer(Extension(discovery::DocumentKind::Named)))
            .route(&standard, get(discovery::authorization_server_document::<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>).layer(Extension(discovery::DocumentKind::Standard)))
            .route(&legacy, get(discovery::authorization_server_document::<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>).layer(Extension(discovery::DocumentKind::Legacy)))
            .route(discovery::OPENID_CONFIGURATION_PATH, get(openid_configuration::<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>))
            .route(jwks_route::JWKS_PATH, get(jwks_route::jwks_json::<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>))
            .with_state(Arc::new(self))
    }
}

// The request snapshot the root routes hand their flows, with the client IP under the configured rules.
pub(crate) fn trusted_snapshot(settings: &TrustedNetworkSettings, parts: &Parts) -> RequestParts {
    RequestParts {
        method: parts.method.as_str().to_owned(),
        uri: parts.uri.clone(),
        headers: parts.headers.clone(),
        client_ip: request_client_ip(settings, parts),
    }
}

// IPAddressUtils.get_mcp_client_ip: X-Forwarded-For counts only from a configured proxy and hop count.
fn request_client_ip(settings: &TrustedNetworkSettings, parts: &Parts) -> Option<String> {
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_string());
    let forwarded_for = header_text(&parts.headers, "x-forwarded-for");
    let forwarded_proto = header_text(&parts.headers, "x-forwarded-proto");
    let host = header_text(&parts.headers, "host");
    let network = NetworkRequest {
        peer: peer.as_deref(),
        x_forwarded_for: forwarded_for.as_deref(),
        x_forwarded_proto: forwarded_proto.as_deref(),
        host: host.as_deref(),
        scheme: parts.uri.scheme_str().unwrap_or_default(),
    };
    get_mcp_client_ip(&network, settings)
}

// LiteLLM's _resolve_mcp_server_by_name_or_id: the name lookup first, then the id.
pub(crate) async fn server_by_name_or_id(
    registry: &SharedRegistry,
    lookup: &str,
    client_ip: Option<&str>,
) -> Option<MCPServer> {
    let servers = registry.read().await;
    servers
        .server_by_name(lookup, client_ip)
        .or_else(|| servers.server_by_id(lookup, client_ip))
        .cloned()
}

// LiteLLM's _resolve_oauth2_server_for_root_endpoints: only a single oauth2 server is unambiguous.
pub(crate) async fn single_oauth2_server(
    registry: &SharedRegistry,
    client_ip: Option<&str>,
) -> Option<MCPServer> {
    let mut oauth2_servers: Vec<MCPServer> = {
        let servers = registry.read().await;
        servers
            .filtered_registry(client_ip)
            .into_iter()
            .filter(|(_server_id, server)| server.fields.auth_type == Some(MCPAuth::Oauth2))
            .map(|(_server_id, server)| server.clone())
            .collect()
    };
    if oauth2_servers.len() != 1 {
        return None;
    }
    oauth2_servers.pop()
}

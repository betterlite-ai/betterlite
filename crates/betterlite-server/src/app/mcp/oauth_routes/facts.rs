mod tests;

use std::error::Error;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request};
use betterlite_auth::trusted_network::request::{
    NetworkRequest, get_mcp_client_ip, is_request_from_trusted_proxy,
};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_mcp::idp_token_exchange::{PrerequisiteSwitch, TokenExchangePrerequisites};
use betterlite_mcp::oauth_resource::base_url::{RequestOrigin, get_request_base_url};
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use betterlite_server_mcp::mcp::oauth_protected::{
    GatewayFacts, GetFailure, RequestFacts, UpstreamGet, UpstreamReply, documents::merge_issuers,
};
use http::{HeaderMap, HeaderValue, Method, Uri, header, request::Parts};
use url::Url;

use crate::app::mcp::core::settings::McpSettings;
use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;
use crate::server::listener::RequestScheme;
use crate::state::ServerState;

#[derive(Clone)]
pub(super) struct Discovery {
    pub(super) server: Arc<ServerState>,
    pub(super) settings: Arc<McpSettings>,
}

// Supply the listener origin before all three routers resolve proxy settings and forwarded headers.
pub(super) fn restore_scheme(request: &mut Request) {
    let uri = request.uri();
    let (None, Some(RequestScheme::Https), Some(path)) = (
        uri.scheme(),
        request.extensions().get::<RequestScheme>(),
        uri.path_and_query(),
    ) else {
        return;
    };
    let host = RequestHost::read(uri, request.headers());
    if let Ok(absolute) = Uri::builder()
        .scheme("https")
        .authority(host.authority)
        .path_and_query(path.clone())
        .build()
    {
        *request.uri_mut() = absolute;
    }
}

impl GatewayFacts for Discovery {
    fn jwt_issuers(&self) -> Vec<String> {
        let routing = &self.server.config.sections.jwt_settings.routing;
        let configured: Vec<_> = routing
            .issuers
            .iter()
            .flatten()
            .map(|entry| Some(entry.issuer.clone()))
            .collect();
        merge_issuers(self.settings.jwt_issuer.as_deref(), &configured)
    }

    fn token_exchange(&self) -> TokenExchangePrerequisites {
        let sections = &self.server.config.sections;
        TokenExchangePrerequisites {
            jwt_auth_enabled: PrerequisiteSwitch(sections.auth_backend_dispatch.enable_jwt_auth.0),
            has_database: PrerequisiteSwitch(self.server.shared.db.is_some()),
            maps_jwts_to_virtual_keys: PrerequisiteSwitch(
                sections.jwt_settings.mapping_configured(),
            ),
        }
    }
}

fn peer(parts: &Parts) -> Option<String> {
    parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|remote| remote.0.ip().to_string())
}

fn network<'request>(
    parts: &'request Parts,
    address: Option<&'request str>,
) -> NetworkRequest<'request> {
    let read = |name: &str| parts.headers.get(name)?.to_str().ok();
    NetworkRequest {
        peer: address,
        x_forwarded_for: read("x-forwarded-for"),
        x_forwarded_proto: read("x-forwarded-proto"),
        host: read("host"),
        scheme: parts.uri.scheme_str().unwrap_or("http"),
    }
}

impl RequestFacts for Discovery {
    fn client_ip(&self, request: &Parts) -> Option<String> {
        let address = peer(request);
        get_mcp_client_ip(
            &network(request, address.as_deref()),
            &self.server.trusted_network.settings,
        )
    }

    fn request_base_url(&self, request: &Parts) -> String {
        let roots = &self.server.config.sections.request_root_paths;
        let root = get_request_root_path(&request.extensions, &roots.server_root_path);
        let base = RequestHost::read(&request.uri, &request.headers).base_url(&root);
        let address = peer(request);
        let source = network(request, address.as_deref());
        let origin = RequestOrigin {
            base_url: &base,
            x_forwarded_proto: source.x_forwarded_proto,
            x_forwarded_host: request
                .headers
                .get("x-forwarded-host")
                .and_then(|host| host.to_str().ok()),
            x_forwarded_port: request
                .headers
                .get("x-forwarded-port")
                .and_then(|port| port.to_str().ok()),
            from_trusted_proxy: is_request_from_trusted_proxy(
                &source,
                &self.server.trusted_network.settings,
            ),
        };
        let proxy = self.settings.proxy_base_url.as_deref().unwrap_or_default();
        get_request_base_url(proxy, &origin)
            .unwrap_or_else(|_error| base.trim_end_matches('/').to_owned())
    }
}

impl UpstreamGet for UpstreamOauthClient {
    async fn get(&self, url: &str, accept: &str) -> Result<UpstreamReply, GetFailure> {
        let mut headers = HeaderMap::new();
        let value =
            HeaderValue::from_str(accept).map_err(|error| GetFailure::Other(error.to_string()))?;
        headers.insert(header::ACCEPT, value);
        let request = OutboundRequest {
            url: Url::parse(url).map_err(|error| GetFailure::Other(error.to_string()))?,
            method: Method::GET,
            query: Vec::new(),
            headers,
            body: RequestBody::Empty,
            deadline: self.deadline,
        };
        let stream = self
            .client
            .send_following(request)
            .await
            .map_err(|error| fetch_error(&error))?;
        let reply = stream
            .buffered(self.client.limits.body_bytes)
            .await
            .map_err(|error| fetch_error(&error))?;
        Ok(UpstreamReply {
            status: reply.status,
            body: reply.body,
        })
    }
}

fn fetch_error(error: &TransportError) -> GetFailure {
    // The pool classifies DNS and TLS handshake failures as Connect.
    if matches!(
        error,
        TransportError::Connect(_)
            | TransportError::ConnectTimeout(_)
            | TransportError::Deadline(_)
            | TransportError::Request(_)
    ) || matches!(error, TransportError::Body(source) if interrupted_read(source))
    {
        GetFailure::Transport(error.to_string())
    } else {
        GetFailure::Other(error.to_string())
    }
}

// Reqwest wraps both Hyper read errors and content decoder errors in a body error.
fn interrupted_read(error: &(dyn Error + 'static)) -> bool {
    let mut cause = error.source();
    while let Some(source) = cause {
        if source.is::<hyper::Error>() {
            return true;
        }
        if let Some(failure) = source.downcast_ref::<io::Error>() {
            return matches!(
                failure.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::Interrupted
                    | io::ErrorKind::TimedOut
            );
        }
        cause = source.source();
    }
    false
}

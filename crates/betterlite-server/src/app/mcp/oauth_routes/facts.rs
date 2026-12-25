mod tests;

use std::sync::Arc;

use axum::http::request::Parts;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_mcp::idp_token_exchange::TokenExchangePrerequisites;
use betterlite_server_mcp::mcp::oauth_browser::reply::request_context;
use betterlite_server_mcp::mcp::oauth_protected::{
    GatewayFacts, GetFailure, RequestFacts, UpstreamGet, UpstreamReply,
};
use http::Method;
use http::header::{ACCEPT, HeaderMap, HeaderValue};
use url::Url;

use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;
use crate::routes::mcp_byok_oauth::RequestBaseUrl;

// get_request_base_url and get_mcp_client_ip under the configured proxy trust, the one origin rule of every MCP OAuth document
pub struct OriginFacts {
    pub network: Arc<TrustedNetworkSettings>,
}

impl RequestFacts for OriginFacts {
    fn request_base_url(&self, request: &Parts) -> String {
        request_context(request, &self.network).base_url
    }

    fn client_ip(&self, request: &Parts) -> Option<String> {
        request_context(request, &self.network).snapshot.client_ip
    }
}

impl RequestBaseUrl for OriginFacts {
    fn base_url(&self, parts: &Parts) -> String {
        request_context(parts, &self.network).base_url
    }
}

// _jwt_auth_issuers and read_token_exchange_prerequisites; the config and the database handle are fixed at startup, so both are read once
pub struct ConfiguredGateway {
    pub jwt_issuers: Vec<String>,
    pub token_exchange: TokenExchangePrerequisites,
}

impl GatewayFacts for ConfiguredGateway {
    fn jwt_issuers(&self) -> Vec<String> {
        self.jwt_issuers.clone()
    }

    fn token_exchange(&self) -> TokenExchangePrerequisites {
        self.token_exchange
    }
}

// the metadata fetch's Oauth2Check GET: any status comes back as a reply, and only what httpx calls a TransportError is one
impl UpstreamGet for UpstreamOauthClient {
    async fn get(&self, url: &str, accept: &str) -> Result<UpstreamReply, GetFailure> {
        let target = Url::parse(url).map_err(|error| GetFailure::Other(error.to_string()))?;
        let accepted =
            HeaderValue::from_str(accept).map_err(|error| GetFailure::Other(error.to_string()))?;
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, accepted);
        let answered = self
            .send(Method::GET, target, headers, RequestBody::Empty)
            .await
            .map_err(|error| get_failure(&error))?;
        Ok(UpstreamReply {
            status: answered.status,
            body: answered.body,
        })
    }
}

// httpx's TransportError covers a refused or failed connection, a timeout and a broken read; a refused redirect or an oversized answer is not one
fn get_failure(error: &TransportError) -> GetFailure {
    let message = error.to_string();
    match error {
        TransportError::Connect(_)
        | TransportError::ConnectTimeout(_)
        | TransportError::Deadline(_)
        | TransportError::Request(_)
        | TransportError::Body(_) => GetFailure::Transport(message),
        TransportError::Rejected(_)
        | TransportError::Build(_)
        | TransportError::HeadersTooLarge { .. }
        | TransportError::BodyTooLarge { .. }
        | TransportError::InvalidHeader { .. }
        | TransportError::MultipartContentType { .. }
        | TransportError::MultipartBoundaryHeader { .. }
        | TransportError::MultipartBoundary { .. }
        | TransportError::Mock(_)
        | TransportError::Closed
        | TransportError::DrainTimeout { .. }
        | TransportError::TooManyRedirects { .. }
        | TransportError::RedirectTarget { .. }
        | TransportError::RedirectUrl { .. }
        | TransportError::RedirectUserinfo
        | TransportError::RedirectScheme { .. }
        | TransportError::InsecureRedirect
        | TransportError::RedirectBody => GetFailure::Other(message),
    }
}

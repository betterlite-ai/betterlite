pub mod authorize;
pub mod code_grant;
pub mod exchange;
pub mod refresh_grant;
pub mod store;
pub mod subject;
pub mod token_request;

mod tests;

use std::future::Future;
use std::sync::Arc;

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use betterlite_mcp::bridge_mint::finish::{BridgeMintReady, BridgeRefreshReady, BridgeTokenBody};
use betterlite_mcp::bridge_mint::grant::TokenResponse as MintTokenResponse;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointClientAuth;
use betterlite_mcp::gateway_dcr::oauth_error::{OauthError, OauthErrorResponse as _};
use betterlite_mcp::oauth_identity_binding::{BindingDenied, EnforceCall, RefreshOwnership};
use betterlite_mcp::oauth_resource::challenge::TOKEN_NO_CACHE_HEADERS;
use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::oauth_state::sealed::BridgeAuthorizationCode;
use betterlite_mcp::redirect_trust::RedirectAllowlists;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use secrecy::SecretString;

use self::exchange::json::UpstreamToken;
use crate::mcp::dcr_flows::{StoreFailure, TransportFailure, UpstreamReply};
use crate::mcp::oauth_routes::ports::{FlowBody, FlowError, FlowReply, RequestParts, TokenArgs};
use betterlite_server_guardrails::failure_hook::ports::Clock;

// The signed-in caller or BYOK credential behind an authorize or token request; B4658 and B4666.
pub trait UserAccess: Send + Sync {
    fn session_user_id(
        &self,
        request: &RequestParts,
    ) -> impl Future<Output = Option<String>> + Send;

    fn authorize_credential_user(
        &self,
        request: &RequestParts,
        server_id: &str,
    ) -> impl Future<Output = Option<String>> + Send;

    fn uses_gateway_credential(&self, request: &RequestParts) -> impl Future<Output = bool> + Send;

    fn extract_user_id(
        &self,
        request: &RequestParts,
    ) -> impl Future<Output = Option<String>> + Send;

    fn can_store_credential(
        &self,
        request: &RequestParts,
        admitted_user_id: Option<&str>,
        server_id: &str,
    ) -> impl Future<Output = bool> + Send;

    fn user_can_reach(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<bool, FlowError>> + Send;
}

// The gateway-bound envelope phases of a DCR bridge (B4666), prepared before the upstream call.
pub trait BridgeMint: Send + Sync {
    fn prepare_mint(
        &self,
        request: &RequestParts,
        server: &MCPServer,
        identity: Option<&BridgeAuthorizationCode>,
    ) -> impl Future<Output = Result<BridgeMintReady, OauthError>> + Send;

    fn prepare_refresh(
        &self,
        server: &MCPServer,
        refresh_token: Option<&str>,
    ) -> impl Future<Output = Result<BridgeRefreshReady, OauthError>> + Send;

    fn finish_mint(
        &self,
        ready: &BridgeMintReady,
        server: &MCPServer,
        token_response: &MintTokenResponse,
        now: DateTime<Utc>,
    ) -> Result<BridgeTokenBody, OauthError>;
}

// B4659's enforce_oauth_identity_binding over the caller's stores.
pub trait IdentityBinding: Send + Sync {
    fn enforce_oauth_identity_binding(
        &self,
        call: &EnforceCall<'_>,
    ) -> impl Future<Output = Result<Option<String>, BindingDenied>> + Send;
}

// The Oauth2Check client: a form post whose header and form values stay secret until it sends them.
pub trait UpstreamForm: Send + Sync {
    fn post_form(
        &self,
        url: &str,
        headers: &[(String, SecretString)],
        form: &[(String, SecretString)],
    ) -> impl Future<Output = Result<UpstreamReply, TransportFailure>> + Send;
}

// _store_per_user_token_server_side's usable values (L636-L648), as B4713's credential row takes them.
pub struct StoredToken<'token> {
    pub access_token: &'token SecretString,
    pub refresh_token: Option<&'token SecretString>,
    pub expires_in: Option<i64>,
    pub scopes: Option<Vec<String>>,
}

// One user's token for one server, as both the credential row and the cache warm take it.
pub struct TokenWrite<'write> {
    pub server: &'write MCPServer,
    pub user_id: &'write str,
    pub token: &'write StoredToken<'write>,
    pub identity_binding_proof: Option<&'write str>,
}

// B4713's per-user credential row and B4715's token cache.
pub trait UserTokenStore: Send + Sync {
    fn store(
        &self,
        write: &TokenWrite<'_>,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send;

    fn warm_cache(
        &self,
        write: &TokenWrite<'_>,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send;
}

// secrets.token_urlsafe over the deployment's random source.
pub trait Random: Send + Sync {
    fn url_safe_token(&self, bytes: usize) -> String;
}

// get_request_base_url over the request origin and the proxy's configured public base.
pub trait RequestBase: Send + Sync {
    fn request_base_url(&self, request: &RequestParts) -> String;
}

// Every collaborator the authorize and token flows need, held in one value rather than in globals.
pub struct AuthFlows<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy> {
    pub join: Join,
    pub users: Users,
    pub bridge: Bridge,
    pub binding: Binding,
    pub form: Form,
    pub faults: Faults,
    pub tokens: Tokens,
    pub entropy: Entropy,
    pub base_url: Arc<dyn RequestBase>,
    pub cipher: Arc<dyn SealCipher + Send + Sync>,
    pub clock: Arc<dyn Clock>,
    pub redirect_allowlists: Arc<RedirectAllowlists>,
}

// The token branch's fixed inputs: the resolved server, the caller's arguments and the client auth.
pub(crate) struct GrantContext<'flow> {
    pub(crate) server: &'flow MCPServer,
    pub(crate) args: &'flow TokenArgs<'flow>,
    pub(crate) token_request: &'flow TokenEndpointClientAuth,
    pub(crate) request_base_url: &'flow str,
    pub(crate) request_user_id: Option<&'flow str>,
}

// What each grant branch prepares before the upstream call.
pub(crate) struct PreparedGrant {
    pub(crate) token_data: Vec<(String, SecretString)>,
    pub(crate) refresh_ownership: Option<RefreshOwnership>,
    pub(crate) bridge_identity: Option<BridgeAuthorizationCode>,
    pub(crate) mint_ready: Option<BridgeMintReady>,
    pub(crate) refresh_scope: Option<String>,
    pub(crate) is_bridge: bool,
}

// A grant branch either hands over its request or answers the client itself (a bridge mint refusal).
pub(crate) enum GrantPrep {
    Ready(PreparedGrant),
    Reply(FlowReply),
}

// The upstream call either yields a token body or a reply the flow returns as is.
pub(crate) enum TokenOutcome {
    Body(UpstreamToken),
    Reply(FlowReply),
}

#[must_use]
pub(crate) fn no_cache_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in TOKEN_NO_CACHE_HEADERS {
        let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(header_value) = HeaderValue::from_str(value) else {
            continue;
        };
        headers.insert(header_name, header_value);
    }
    headers
}

// The RFC 6749 5.2 body shape every mint refusal and invalid refresh answers with.
#[must_use]
pub(crate) fn oauth_error_reply(error: &OauthError) -> FlowReply {
    let body = error.body();
    let mut detail = IndexMap::new();
    detail.insert("error".to_owned(), Json::Text(body.error.to_string()));
    detail.insert(
        "error_description".to_owned(),
        Json::Text(body.error_description.to_owned()),
    );
    FlowReply {
        status: StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY),
        headers: no_cache_headers(),
        body: FlowBody::Json(Json::Object(detail)),
    }
}

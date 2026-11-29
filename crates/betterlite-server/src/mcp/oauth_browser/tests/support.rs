use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::mcp_user_credentials::types::{CredentialType, OAuthCredentialPayload};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::gateway_authorize::reply::{ConsentPage, FlowTokenSource, RenderConsentPage};
use betterlite_mcp::gateway_dcr::ports::{
    ConsentTeam, LookupConsentTeams, LookupServerReachability, ReloadUserFailure,
};
use betterlite_mcp::gateway_dcr::single_use::{
    ClaimAuthority, ClaimBackend, ClaimBackendError, SingleUseGuard,
};
use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::oauth_state::state::{OauthState, encode_state};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use chrono::{DateTime, FixedOffset, TimeZone as _, Utc};
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;
use tower::ServiceExt as _;

use crate::failure_hook::ports::Clock;
use crate::mcp::oauth_browser::OauthBrowser;
use crate::mcp::oauth_browser::ports::{
    CredentialRead, ReadFailure, RedirectTrust, SessionReader, TrustRejection,
};
use crate::mcp::oauth_routes::ports::{
    AuthorizeArgs, EphemeralDcrClient, FlowBody, FlowError, FlowReply, OauthFlows, RegisterArgs,
    RequestParts, ResolveArgs, SealedCode, TokenArgs,
};

const RESPONSE_BODY_LIMIT: usize = 0x0010_0000;
const HOST: (&str, &str) = ("host", "proxy.example.test");

pub(crate) fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
        .single()
        .expect("the fixed instant exists")
}

pub(crate) struct FakeClock {
    pub(crate) now: DateTime<Utc>,
}

impl Clock for FakeClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.now.fixed_offset()
    }
}

pub(crate) struct PlainCipher;

impl SealCipher for PlainCipher {
    fn encrypt(&self, plain: &str) -> String {
        plain.to_owned()
    }

    fn decrypt(&self, value: &str, _field: &str) -> Option<String> {
        Some(value.to_owned())
    }
}

pub(crate) struct RefusingCipher;

impl SealCipher for RefusingCipher {
    fn encrypt(&self, plain: &str) -> String {
        plain.to_owned()
    }

    fn decrypt(&self, _value: &str, _field: &str) -> Option<String> {
        None
    }
}

#[derive(Clone, Default)]
pub(crate) struct Calls {
    entries: Arc<Mutex<Vec<String>>>,
}

impl Calls {
    pub(crate) fn entries(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn push(&self, call: String) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

#[derive(Clone)]
pub(crate) struct FakeFlows {
    pub(crate) calls: Calls,
    pub(crate) reply: FlowReply,
    pub(crate) failure: Option<FlowError>,
    pub(crate) redirect_uris: Option<Vec<String>>,
    pub(crate) base_url: String,
}

impl Default for FakeFlows {
    fn default() -> Self {
        Self {
            calls: Calls::default(),
            reply: json_reply(StatusCode::OK, r#"{"access_token":"upstream-token"}"#),
            failure: None,
            redirect_uris: None,
            base_url: "https://proxy.example.test".to_owned(),
        }
    }
}

enum FlowLog<'log> {
    Authorize(AuthorizeArgs<'log>),
    Register(RegisterArgs<'log>),
}

impl FakeFlows {
    pub(crate) fn with_reply(mut self, reply: FlowReply) -> Self {
        self.reply = reply;
        self
    }

    pub(crate) fn with_failure(mut self, failure: FlowError) -> Self {
        self.failure = Some(failure);
        self
    }

    pub(crate) fn with_redirect_uris(mut self, uris: Vec<String>) -> Self {
        self.redirect_uris = Some(uris);
        self
    }

    fn outcome(&self) -> Result<FlowReply, FlowError> {
        self.failure.clone().map_or(Ok(self.reply.clone()), Err)
    }

    fn recording(&self, call: String) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.calls.push(call);
        ready(self.outcome())
    }

    fn log(&self, entry: FlowLog<'_>) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        let call = match entry {
            FlowLog::Authorize(args) => format!(
                "authorize server={} client={} redirect={} state={} scope={:?} ephemeral={:?}",
                args.server.fields.server_id,
                args.client_id,
                args.redirect_uri,
                args.state,
                args.scope,
                args.ephemeral_dcr_client
                    .map(|client| client.client_id.as_str()),
            ),
            FlowLog::Register(args) => {
                let grants = args.grant_types.map(|values| {
                    values
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<String>>()
                });
                format!(
                    "register server={} client_name={:?} grants={grants:?} method={:?} fallback={} persist={} redirects={:?}",
                    args.server.fields.server_id,
                    args.client_name,
                    args.token_endpoint_auth_method,
                    args.fallback_client_id,
                    args.persist_credentials,
                    args.client_redirect_uris,
                )
            }
        };
        self.recording(call)
    }
}

impl OauthFlows for FakeFlows {
    fn resolve_ephemeral_dcr_client(
        &self,
        _args: ResolveArgs<'_>,
    ) -> impl Future<Output = Result<Option<EphemeralDcrClient>, FlowError>> + Send {
        ready(Ok(None))
    }

    fn authorize_with_server(
        &self,
        args: AuthorizeArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.log(FlowLog::Authorize(args))
    }

    fn exchange_token_with_server(
        &self,
        args: TokenArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.recording(format!("exchange server={}", args.server.fields.server_id))
    }

    fn register_client_with_server(
        &self,
        args: RegisterArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.log(FlowLog::Register(args))
    }

    fn redeem_passthrough_code(
        &self,
        _code: Option<&str>,
        _server: &MCPServer,
        _code_verifier: Option<&str>,
    ) -> Result<Option<SealedCode>, FlowError> {
        Ok(None)
    }

    fn client_supplied_redirect_uris(&self, value: Option<&JsonValue>) -> Option<Vec<String>> {
        self.calls.push(format!(
            "redirect_uris {:?}",
            value.map(ToString::to_string)
        ));
        self.redirect_uris.clone()
    }

    fn request_base_url(&self, request: &RequestParts) -> String {
        self.calls
            .push(format!("base_url path={}", request.uri.path()));
        self.base_url.clone()
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeTeams {
    pub(crate) teams: Vec<ConsentTeam>,
    pub(crate) failure: Option<ReloadUserFailure>,
}

impl LookupConsentTeams for FakeTeams {
    fn consent_teams(
        &self,
        _user_id: &str,
    ) -> impl Future<Output = Result<Vec<ConsentTeam>, ReloadUserFailure>> + Send {
        let outcome = match self.failure {
            Some(failure) => Err(failure),
            None => Ok(self.teams.clone()),
        };
        ready(outcome)
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeReach {
    pub(crate) reachable: bool,
}

impl LookupServerReachability for FakeReach {
    fn reachable(&self, _user_id: &str, _server_id: &str) -> impl Future<Output = bool> + Send {
        ready(self.reachable)
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeSessions {
    pub(crate) user_id: Option<String>,
}

impl SessionReader for FakeSessions {
    fn session_user_id(
        &self,
        _parts: &RequestParts,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(self.user_id.clone())
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeRedirects {
    pub(crate) rejection: Option<TrustRejection>,
    pub(crate) calls: Calls,
}

impl RedirectTrust for FakeRedirects {
    fn validate(&self, _parts: &RequestParts, redirect_uri: &str) -> Result<(), TrustRejection> {
        self.calls.push(format!("validate {redirect_uri}"));
        match &self.rejection {
            Some(rejection) => Err(rejection.clone()),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeCredentials {
    pub(crate) credential: Option<OAuthCredentialPayload>,
    pub(crate) failure: Option<ReadFailure>,
}

impl CredentialRead for FakeCredentials {
    fn credential(
        &self,
        _user_id: &str,
        _server_id: &str,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, ReadFailure>> + Send {
        if let Some(failure) = self.failure {
            return ready(Err(failure));
        }
        ready(Ok(self.credential.clone()))
    }
}

pub(crate) struct UnavailableClaims;

impl ClaimBackend for UnavailableClaims {
    fn increment(
        &self,
        _key: &str,
        _ttl_seconds: i64,
    ) -> impl Future<Output = Result<u64, ClaimBackendError>> + Send {
        ready(Err(ClaimBackendError))
    }

    fn read(
        &self,
        _key: &str,
    ) -> impl Future<Output = Result<Option<u64>, ClaimBackendError>> + Send {
        ready(Err(ClaimBackendError))
    }
}

pub(crate) struct FakeTokens;

impl FlowTokenSource for FakeTokens {
    fn fresh_token(&self) -> String {
        "fresh-token".to_owned()
    }
}

pub(crate) struct FakeConsentPage;

impl RenderConsentPage for FakeConsentPage {
    fn render(&self, page: ConsentPage<'_>) -> String {
        format!(
            "consent {} {} {} {}",
            page.client_origin, page.user_id, page.flow_handle, page.complete_url
        )
    }
}

pub(crate) struct TestBrowser {
    pub(crate) servers: Vec<MCPServer>,
    pub(crate) flows: FakeFlows,
    pub(crate) seal_cipher: Arc<dyn SealCipher + Send + Sync>,
    pub(crate) consent_teams: FakeTeams,
    pub(crate) reachability: FakeReach,
    pub(crate) sessions: FakeSessions,
    pub(crate) redirects: FakeRedirects,
    pub(crate) credentials: FakeCredentials,
    pub(crate) now: DateTime<Utc>,
    pub(crate) token_expiry_buffer_seconds: i64,
    pub(crate) token_exchange_available: bool,
    pub(crate) native_callbacks: Vec<String>,
    pub(crate) trusted_network: TrustedNetworkSettings,
}

impl Default for TestBrowser {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            flows: FakeFlows::default(),
            seal_cipher: Arc::new(PlainCipher),
            consent_teams: FakeTeams::default(),
            reachability: FakeReach::default(),
            sessions: FakeSessions::default(),
            redirects: FakeRedirects::default(),
            credentials: FakeCredentials::default(),
            now: fixed_now(),
            token_expiry_buffer_seconds: 0,
            token_exchange_available: false,
            native_callbacks: Vec::new(),
            trusted_network: TrustedNetworkSettings::default(),
        }
    }
}

impl TestBrowser {
    pub(crate) fn with_servers(mut self, servers: Vec<MCPServer>) -> Self {
        self.servers = servers;
        self
    }

    pub(crate) fn with_flows(mut self, flows: FakeFlows) -> Self {
        self.flows = flows;
        self
    }

    pub(crate) fn with_seal_cipher(mut self, cipher: Arc<dyn SealCipher + Send + Sync>) -> Self {
        self.seal_cipher = cipher;
        self
    }

    pub(crate) fn with_sessions(mut self, sessions: FakeSessions) -> Self {
        self.sessions = sessions;
        self
    }

    pub(crate) fn with_redirects(mut self, redirects: FakeRedirects) -> Self {
        self.redirects = redirects;
        self
    }

    pub(crate) fn with_token_exchange(mut self) -> Self {
        self.token_exchange_available = true;
        self
    }

    pub(crate) fn router(self) -> Router {
        OauthBrowser {
            registry: registry(self.servers),
            seal_cipher: self.seal_cipher,
            flows: self.flows,
            cipher: db_cipher(),
            tokens: Arc::new(FakeTokens),
            consent_page: Arc::new(FakeConsentPage),
            guard: SingleUseGuard::from(ClaimAuthority::Shared(UnavailableClaims)),
            consent_teams: self.consent_teams,
            reachability: self.reachability,
            sessions: self.sessions,
            redirects: self.redirects,
            credentials: self.credentials,
            clock: Arc::new(FakeClock { now: self.now }),
            trusted_network: self.trusted_network,
            token_exchange_available: self.token_exchange_available,
            native_callbacks: self.native_callbacks,
            token_expiry_buffer_seconds: self.token_expiry_buffer_seconds,
        }
        .routes()
    }
}

pub(crate) fn registry(servers: Vec<MCPServer>) -> SharedRegistry {
    Arc::new(RwLock::new(ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        servers,
        Vec::new(),
    )))
}

pub(crate) fn db_cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("b7971-browser-salt")),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(crate) fn server(server_id: &str, extra: &str) -> MCPServer {
    server_named(server_id, server_id, extra)
}

pub(crate) fn server_named(server_id: &str, name: &str, extra: &str) -> MCPServer {
    let encoded = format!(
        r#"{{"server_id":"{server_id}","name":"{name}","transport":"sse","url":"https://mcp.example.test/sse"{extra}}}"#
    );
    serde_json::from_str(&encoded).expect("the synthetic MCP server decodes")
}

pub(crate) fn oauth_server(server_id: &str) -> MCPServer {
    server(server_id, r#","auth_type":"oauth2""#)
}

pub(crate) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the literal is JSON")
}

pub(crate) fn json_value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the literal is JSON")
}

pub(crate) fn oauth_state(base_url: &str, original_state: &str) -> OauthState {
    OauthState {
        base_url: base_url.to_owned(),
        client_redirect_uri: None,
        code_challenge: None,
        code_challenge_method: None,
        dcr_client_id: None,
        dcr_client_secret: None,
        dcr_token_endpoint_auth_method: None,
        litellm_user_id: None,
        mcp_server_id: None,
        oauth_nonce: None,
        original_state: original_state.to_owned(),
    }
}

pub(crate) fn encoded_state(state: &OauthState) -> String {
    encode_state(&PlainCipher, state)
}

pub(crate) fn credential(
    access_token: Option<&str>,
    refresh_token: Option<&str>,
    expires_at: Option<&str>,
) -> OAuthCredentialPayload {
    OAuthCredentialPayload {
        access_token: access_token.map(|text| SecretString::from(text.to_owned())),
        credential_type: CredentialType::Oauth2,
        refresh_token: refresh_token.map(|text| SecretString::from(text.to_owned())),
        expires_at: expires_at.map(str::to_owned),
        connected_at: None,
        scopes: None,
        identity_binding_proof: None,
        server_id: None,
    }
}

fn request(method: &str, uri: &str, headers: &[(&str, &str)], body: Body) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(body).expect("the test request builds")
}

pub(crate) fn get_request(uri: &str) -> Request<Body> {
    request("GET", uri, &[HOST], Body::empty())
}

pub(crate) fn get_request_with(uri: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut merged = vec![HOST];
    merged.extend_from_slice(headers);
    request("GET", uri, &merged, Body::empty())
}

pub(crate) fn post_form(uri: &str, body: &str) -> Request<Body> {
    let headers = [HOST, ("content-type", "application/x-www-form-urlencoded")];
    request("POST", uri, &headers, Body::from(body.to_owned()))
}

pub(crate) fn post_json(uri: &str, body: &str) -> Request<Body> {
    let headers = [HOST, ("content-type", "application/json")];
    request("POST", uri, &headers, Body::from(body.to_owned()))
}

pub(crate) async fn send(router: Router, request: Request<Body>) -> Response {
    router.oneshot(request).await.expect("the router answers")
}

pub(crate) async fn response_bytes(response: Response) -> Vec<u8> {
    to_bytes(response.into_body(), RESPONSE_BODY_LIMIT)
        .await
        .expect("the response body is readable")
        .to_vec()
}

pub(crate) async fn response_json(response: Response) -> Json {
    serde_json::from_slice(&response_bytes(response).await).expect("the response body is JSON")
}

pub(crate) async fn response_text(response: Response) -> String {
    String::from_utf8(response_bytes(response).await).expect("the response body is UTF-8")
}

pub(crate) async fn response_as<T>(response: Response) -> T
where
    T: DeserializeOwned,
{
    serde_json::from_slice(&response_bytes(response).await)
        .expect("the response body matches the expected shape")
}

pub(crate) fn header_text(response: &Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .expect("the header is present")
        .to_str()
        .expect("the header is text")
        .to_owned()
}

pub(crate) fn set_cookies(response: &Response) -> Vec<String> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| {
            value
                .to_str()
                .expect("the cookie header is text")
                .to_owned()
        })
        .collect()
}

pub(crate) fn json_reply(status: StatusCode, body: &str) -> FlowReply {
    FlowReply {
        status,
        headers: HeaderMap::new(),
        body: FlowBody::Json(json(body)),
    }
}

#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use aws_lc_rs::error::Unspecified;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_config::sections::settings::JsonValue as ConfigJson;
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_guardrails::mcp_jwt_signer::jwks_document::{JwkKey, JwksDocument};
use betterlite_mcp::gateway_dcr::ports::{
    RefuseProxyCredential, RefuseSubjectToken, ReloadUser, ReloadUserFailure,
};
use betterlite_mcp::gateway_dcr::single_use::{
    ClaimAuthority, ClaimBackend, ClaimBackendError, SingleUseGuard,
};
use betterlite_mcp::gateway_token::support::SessionEntropy;
use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::RwLock;
use tower::ServiceExt as _;

use crate::mcp::auth_flows::{RequestBase, no_cache_headers};
use crate::mcp::dcr_flows::tests::testing::{FakeClock, PROXY_BASE, fixed_now};
use crate::mcp::oauth_root::{JwtSigner, OauthRoot};
use crate::mcp::oauth_routes::ports::{
    AuthorizeArgs, EphemeralDcrClient, FlowBody, FlowError, FlowReply, OauthFlows, RegisterArgs,
    RequestParts, ResolveArgs, RouteAuth, SealedCode, TokenArgs,
};
use betterlite_server_base::key_headers::parse_key_header;
use betterlite_server_guardrails::failure_hook::ports::Clock;

pub(crate) const DENIED: &str = "invalid key";

#[derive(Clone, Default)]
pub(crate) struct Calls {
    entries: Arc<Mutex<Vec<String>>>,
}

impl Calls {
    pub(crate) fn push(&self, line: String) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// The OauthFlows port as the routes read it: a fixed base url, a recorded exchange and a canned reply.
pub(crate) struct FakeFlows {
    base_url: String,
    configured: Mutex<Option<Result<FlowReply, FlowError>>>,
    pub(crate) calls: Calls,
}

impl FakeFlows {
    pub(crate) fn new() -> Self {
        Self {
            base_url: PROXY_BASE.to_owned(),
            configured: Mutex::new(None),
            calls: Calls::default(),
        }
    }

    pub(crate) fn replying(self, reply: Result<FlowReply, FlowError>) -> Self {
        *self
            .configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(reply);
        self
    }

    pub(crate) fn recorder(&self) -> Calls {
        self.calls.clone()
    }

    fn take_reply(&self) -> Result<FlowReply, FlowError> {
        self.configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| Ok(json_reply()))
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
        _args: AuthorizeArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        ready(self.take_reply())
    }

    fn exchange_token_with_server(
        &self,
        args: TokenArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.calls.push(format!(
            "exchange server={} grant={} code={:?} redirect={:?} client={} secret={:?} verifier={:?} refresh={:?} scope={:?} auth_method={:?}",
            args.server.fields.server_id,
            args.grant_type,
            args.code,
            args.redirect_uri,
            args.client_id,
            args.client_secret.map(|secret| secret.expose_secret().to_owned()),
            args.code_verifier,
            args.refresh_token,
            args.scope,
            args.client_token_endpoint_auth_method,
        ));
        ready(self.take_reply())
    }

    fn register_client_with_server(
        &self,
        _args: RegisterArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        ready(self.take_reply())
    }

    fn redeem_passthrough_code(
        &self,
        _code: Option<&str>,
        _server: &MCPServer,
        _code_verifier: Option<&str>,
    ) -> Result<Option<SealedCode>, FlowError> {
        Ok(None)
    }

    fn client_supplied_redirect_uris(&self, _value: Option<&ConfigJson>) -> Option<Vec<String>> {
        None
    }

    fn request_base_url(&self, _request: &RequestParts) -> String {
        self.base_url.clone()
    }
}

pub(crate) fn json_reply() -> FlowReply {
    FlowReply {
        status: StatusCode::OK,
        headers: no_cache_headers(),
        body: FlowBody::Json(Json::Text("exchange".to_owned())),
    }
}

pub(crate) fn jwks_document() -> JwksDocument {
    JwksDocument {
        keys: vec![JwkKey {
            kty: "RSA",
            alg: "RS256",
            usage: "sig",
            kid: "kid-1".to_owned(),
            modulus: "modulus".to_owned(),
            exponent: "AQAB".to_owned(),
        }],
    }
}

pub(crate) struct FakeSigner {
    document: Option<JwksDocument>,
    max_age: u32,
}

pub(crate) fn no_signer() -> FakeSigner {
    FakeSigner {
        document: None,
        max_age: 0,
    }
}

pub(crate) fn signing() -> FakeSigner {
    signing_with(3600)
}

pub(crate) fn signing_with(max_age: u32) -> FakeSigner {
    FakeSigner {
        document: Some(jwks_document()),
        max_age,
    }
}

impl JwtSigner for FakeSigner {
    fn jwks(&self) -> Option<JwksDocument> {
        self.document.clone()
    }

    fn jwks_max_age(&self) -> u32 {
        self.max_age
    }
}

pub(crate) struct FakeClaims;

impl ClaimBackend for FakeClaims {
    fn increment(
        &self,
        _key: &str,
        _ttl_seconds: i64,
    ) -> impl Future<Output = Result<u64, ClaimBackendError>> + Send {
        ready(Ok(1))
    }

    fn read(
        &self,
        _key: &str,
    ) -> impl Future<Output = Result<Option<u64>, ClaimBackendError>> + Send {
        ready(Ok(None))
    }
}

pub(crate) struct FakeReload;

impl ReloadUser for FakeReload {
    fn reload_user(
        &self,
        _user_id: &str,
    ) -> impl Future<Output = Option<ReloadUserFailure>> + Send {
        ready(None)
    }
}

pub(crate) struct FakeAuth {
    deny: bool,
    seen: Option<Calls>,
    builder_parse: bool,
}

impl FakeAuth {
    pub(crate) const fn allowing() -> Self {
        Self {
            deny: false,
            seen: None,
            builder_parse: false,
        }
    }

    pub(crate) const fn denying() -> Self {
        Self {
            deny: true,
            seen: None,
            builder_parse: false,
        }
    }

    pub(crate) fn recording(calls: Calls) -> Self {
        Self {
            deny: false,
            seen: Some(calls),
            builder_parse: false,
        }
    }

    pub(crate) fn parsing(calls: Calls) -> Self {
        Self {
            deny: false,
            seen: Some(calls),
            builder_parse: true,
        }
    }
}

impl RouteAuth for FakeAuth {
    fn authenticate(
        &self,
        _request: &RequestParts,
        api_key: &str,
        _request_data: &RequestData,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AuthFailure>> + Send {
        let presented = if self.builder_parse {
            parse_key_header(header::AUTHORIZATION.as_str(), api_key.as_bytes())
                .map_or_else(String::new, |secret| secret.expose_secret().to_owned())
        } else {
            api_key.to_owned()
        };
        if let Some(seen) = &self.seen {
            seen.push(presented.clone());
        }
        if self.deny || (self.builder_parse && presented.is_empty()) {
            return ready(Err(AuthFailure::Http {
                detail: DENIED.to_owned(),
                param: None,
                status_code: 401,
                invalid_virtual_key: true,
            }));
        }
        ready(Ok(UserAPIKeyAuth::construct(AuthInput::Dict(
            BTreeMap::new(),
        ))
        .expect("the empty auth fixture builds")))
    }
}

pub(crate) struct FakeEntropy;

impl SessionEntropy for FakeEntropy {
    fn jti(&self) -> Result<[u8; 16], Unspecified> {
        Ok([7_u8; 16])
    }
}

pub(crate) struct FakeSealCipher;

impl SealCipher for FakeSealCipher {
    fn encrypt(&self, plain: &str) -> String {
        format!("sealed:{plain}")
    }

    fn decrypt(&self, value: &str, _field: &str) -> Option<String> {
        value.strip_prefix("sealed:").map(str::to_owned)
    }
}

pub(crate) struct FixedBase;

impl RequestBase for FixedBase {
    fn request_base_url(&self, _request: &RequestParts) -> String {
        PROXY_BASE.to_owned()
    }
}

pub(crate) fn test_cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: None,
            algorithm: Algorithm::Aes256Gcm,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(crate) fn registry(servers: Vec<MCPServer>) -> SharedRegistry {
    Arc::new(RwLock::new(ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        Vec::new(),
        servers,
    )))
}

pub(crate) type TestRoot = OauthRoot<
    FakeFlows,
    FakeSigner,
    FakeClaims,
    FakeReload,
    RefuseProxyCredential,
    RefuseSubjectToken,
    (),
    FakeAuth,
>;

pub(crate) fn root(
    flows: FakeFlows,
    signer: FakeSigner,
    auth: FakeAuth,
    servers: Vec<MCPServer>,
) -> TestRoot {
    root_with_key(flows, signer, auth, servers, None)
}

fn root_with_key(
    flows: FakeFlows,
    signer: FakeSigner,
    auth: FakeAuth,
    servers: Vec<MCPServer>,
    master_key: Option<SecretString>,
) -> TestRoot {
    let seal_cipher: Arc<dyn SealCipher + Send + Sync> = Arc::new(FakeSealCipher);
    let entropy: Arc<dyn SessionEntropy> = Arc::new(FakeEntropy);
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(fixed_now()));
    OauthRoot {
        registry: registry(servers),
        master_key,
        signing: SigningConfig::Absent,
        trusted_network: Arc::new(TrustedNetworkSettings::default()),
        seal_cipher,
        cipher: test_cipher(),
        guard: SingleUseGuard::from(ClaimAuthority::Shared(FakeClaims)),
        flows,
        signer,
        route_auth: auth,
        reload_user: FakeReload,
        mint_proxy_credential: RefuseProxyCredential,
        subject_tokens: RefuseSubjectToken,
        exchange_context: (),
        entropy,
        clock,
        well_known_suffix: String::new(),
    }
}

pub(crate) struct Fixture {
    pub(crate) router: Router,
    pub(crate) calls: Calls,
}

fn build(flows: FakeFlows, signer: FakeSigner, auth: FakeAuth, servers: Vec<MCPServer>) -> Fixture {
    build_with_key(flows, signer, auth, servers, None)
}

fn build_with_key(
    flows: FakeFlows,
    signer: FakeSigner,
    auth: FakeAuth,
    servers: Vec<MCPServer>,
    master_key: Option<SecretString>,
) -> Fixture {
    let calls = flows.recorder();
    Fixture {
        router: root_with_key(flows, signer, auth, servers, master_key).router(),
        calls,
    }
}

pub(crate) fn fixture(servers: Vec<MCPServer>, signer: FakeSigner) -> Fixture {
    build(FakeFlows::new(), signer, FakeAuth::allowing(), servers)
}

pub(crate) fn denying(servers: Vec<MCPServer>, signer: FakeSigner) -> Fixture {
    build(FakeFlows::new(), signer, FakeAuth::denying(), servers)
}

pub(crate) fn with_flows(servers: Vec<MCPServer>, signer: FakeSigner, flows: FakeFlows) -> Fixture {
    build(flows, signer, FakeAuth::allowing(), servers)
}

pub(crate) fn signed(servers: Vec<MCPServer>, signer: FakeSigner, master_key: &str) -> Fixture {
    build_with_key(
        FakeFlows::new(),
        signer,
        FakeAuth::allowing(),
        servers,
        Some(SecretString::from(master_key.to_owned())),
    )
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: String,
}

impl Reply {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let value = self.headers.get(name)?;
        value.to_str().ok()
    }
}

pub(crate) fn get(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("the test request builds")
}

pub(crate) fn form_post(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .expect("the test request builds")
}

pub(crate) fn empty_post(uri: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .body(Body::empty())
        .expect("the test request builds")
}

// A request arriving from a trusted loopback proxy, claiming the given client through X-Forwarded-For.
pub(crate) fn proxied(mut request: Request<Body>, client_ip: &str) -> Request<Body> {
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))));
    request.headers_mut().insert(
        "x-forwarded-for",
        HeaderValue::from_str(client_ip).expect("the client ip header builds"),
    );
    request
}

pub(crate) fn trusted_proxy_settings() -> TrustedNetworkSettings {
    TrustedNetworkSettings {
        proxy_base_url: String::new(),
        use_x_forwarded_for: true,
        trusted_proxy_ranges: None,
        mcp_trusted_proxy_ranges: Some(vec!["127.0.0.1/32".to_owned()]),
        mcp_xff_num_trusted_hops: Some(1),
    }
}

pub(crate) async fn call(router: &Router, request: Request<Body>) -> Reply {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("the test router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    Reply {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).expect("the response body is UTF-8"),
    }
}

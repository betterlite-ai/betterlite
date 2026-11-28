use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset, TimeZone as _, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::sync::RwLock;
use tower::ServiceExt as _;

use crate::failure_hook::ports::Clock;
use crate::mcp::oauth_routes::OauthRoutes;
use crate::mcp::oauth_routes::ports::{
    AuthorizeArgs, EphemeralDcrClient, FlowBody, FlowError, FlowReply, OauthFlows, RegisterArgs,
    RequestParts, RouteAuth, SealedCode, SessionLookup, TokenArgs,
};

pub(crate) const MASTER_KEY: &str = "sk-test-master-key";
pub(crate) const COOKIE_KEY: &str = "sk-cookie-login";
const RESPONSE_BODY_LIMIT: usize = 0x0010_0000;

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

pub(crate) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the literal is JSON")
}

pub(crate) fn sign(claims: &Json, master_key: &str, algorithm: Algorithm) -> String {
    encode(
        &Header::new(algorithm),
        claims,
        &EncodingKey::from_secret(master_key.as_bytes()),
    )
    .expect("the test token encodes")
}

pub(crate) fn login_cookie(claims: &str) -> String {
    sign(&json(claims), MASTER_KEY, Algorithm::HS256)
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

pub(crate) fn delegate_server(server_id: &str) -> MCPServer {
    server(
        server_id,
        r#","auth_type":"oauth2","delegate_auth_to_upstream":true"#,
    )
}

pub(crate) fn server_not_oauth2_message(name: &str, auth_type: &str) -> String {
    format!(
        "MCP server '{name}' does not use OAuth (auth_type={auth_type}). This server does not support the authorization-code flow; it has no client_id, authorize, token, or registration endpoint. Access is controlled by the server's configured auth_type and access groups"
    )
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

pub(crate) fn routes(
    flows: FakeFlows,
    auth: FakeAuth,
    sessions: FakeSessions,
    registry: SharedRegistry,
) -> OauthRoutes<FakeFlows, FakeAuth, FakeSessions> {
    OauthRoutes {
        flows,
        route_auth: auth,
        sessions,
        registry,
        master_key: Some(SecretString::from(MASTER_KEY)),
        clock: Arc::new(FakeClock { now: fixed_now() }),
    }
}

pub(crate) fn harness_with(
    server: Option<MCPServer>,
    forbidden: bool,
    flows: FakeFlows,
    auth: FakeAuth,
) -> (Router, FakeFlows, FakeAuth) {
    let app = routes(
        flows.clone(),
        auth.clone(),
        FakeSessions { server, forbidden },
        registry(Vec::new()),
    )
    .router();
    (app, flows, auth)
}

pub(crate) fn get(uri: &str) -> Request<Body> {
    request_with("GET", uri, &[], None)
}

pub(crate) fn get_with(uri: &str, headers: &[(&str, &str)]) -> Request<Body> {
    request_with("GET", uri, headers, None)
}

pub(crate) fn post_form(uri: &str, headers: &[(&str, &str)], body: &str) -> Request<Body> {
    request_with(
        "POST",
        uri,
        headers,
        Some(("application/x-www-form-urlencoded", body)),
    )
}

pub(crate) fn post_json(uri: &str, headers: &[(&str, &str)], body: &str) -> Request<Body> {
    request_with("POST", uri, headers, Some(("application/json", body)))
}

fn request_with(
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    payload: Option<(&str, &str)>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let body = match payload {
        Some((content_type, text)) => {
            builder = builder.header(header::CONTENT_TYPE, content_type);
            Body::from(text.to_owned())
        }
        None => Body::empty(),
    };
    builder.body(body).expect("the test request builds")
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

pub(crate) async fn response_as<T: DeserializeOwned>(response: Response) -> T {
    serde_json::from_slice(&response_bytes(response).await)
        .expect("the response body matches the expected shape")
}

#[derive(Deserialize)]
pub(crate) struct DetailBody<T> {
    pub(crate) detail: T,
}

#[derive(Deserialize)]
pub(crate) struct RejectionBody {
    pub(crate) error: String,
    pub(crate) message: String,
}

#[derive(Deserialize)]
pub(crate) struct ValidationItem {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) loc: Vec<String>,
    pub(crate) msg: String,
}

#[derive(Deserialize)]
pub(crate) struct ErrorBody {
    pub(crate) error: ErrorDetail,
}

#[derive(Deserialize)]
pub(crate) struct ErrorDetail {
    pub(crate) message: String,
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

    fn push(&self, call: String) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

#[derive(Clone)]
pub(crate) struct FakeFlows {
    pub(crate) calls: Calls,
    pub(crate) ephemeral: Option<EphemeralDcrClient>,
    pub(crate) sealed: Option<SealedCode>,
    pub(crate) reply: FlowReply,
    pub(crate) redirect_uris: Option<Vec<String>>,
    pub(crate) base_url: String,
    pub(crate) failure: Option<FlowError>,
}

impl Default for FakeFlows {
    fn default() -> Self {
        Self {
            calls: Calls::default(),
            ephemeral: None,
            sealed: None,
            reply: json_reply(StatusCode::OK, r#"{"access_token":"upstream-token"}"#),
            redirect_uris: None,
            base_url: "https://proxy.example.test".to_owned(),
            failure: None,
        }
    }
}

impl FakeFlows {
    fn outcome(&self) -> Result<FlowReply, FlowError> {
        self.failure.clone().map_or(Ok(self.reply.clone()), Err)
    }

    pub(crate) fn with_sealed(mut self, sealed: SealedCode) -> Self {
        self.sealed = Some(sealed);
        self
    }

    pub(crate) fn with_ephemeral(mut self, client: EphemeralDcrClient) -> Self {
        self.ephemeral = Some(client);
        self
    }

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
}

pub(crate) fn json_reply(status: StatusCode, body: &str) -> FlowReply {
    FlowReply {
        status,
        headers: HeaderMap::new(),
        body: FlowBody::Json(json(body)),
    }
}

pub(crate) fn redirect_reply(location: &str) -> FlowReply {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_str(location).expect("the location header is valid"),
    );
    FlowReply {
        status: StatusCode::FOUND,
        headers,
        body: FlowBody::Redirect,
    }
}

impl OauthFlows for FakeFlows {
    fn resolve_ephemeral_dcr_client(
        &self,
        request: &RequestParts,
        server: &MCPServer,
        code_challenge: Option<&str>,
        code_challenge_method: Option<&str>,
        redirect_uri: &str,
    ) -> impl Future<Output = Result<Option<EphemeralDcrClient>, FlowError>> + Send {
        self.calls.push(format!(
            "resolve method={} server={} challenge={code_challenge:?} challenge_method={code_challenge_method:?} redirect={redirect_uri}",
            request.method, server.fields.server_id
        ));
        let minted = self.ephemeral.clone();
        ready(self.failure.clone().map_or(Ok(minted), Err))
    }

    fn authorize_with_server(
        &self,
        args: AuthorizeArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.calls.push(authorize_call(&args));
        ready(self.outcome())
    }

    fn exchange_token_with_server(
        &self,
        args: TokenArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.calls.push(exchange_call(&args));
        ready(self.outcome())
    }

    fn register_client_with_server(
        &self,
        args: RegisterArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.calls.push(register_call(&args));
        ready(self.outcome())
    }

    fn redeem_passthrough_code(
        &self,
        code: Option<&str>,
        server: &MCPServer,
        code_verifier: Option<&str>,
    ) -> Result<Option<SealedCode>, FlowError> {
        self.calls.push(format!(
            "redeem server={} code={code:?} verifier={code_verifier:?}",
            server.fields.server_id
        ));
        self.failure.clone().map_or(Ok(self.sealed.clone()), Err)
    }

    fn client_supplied_redirect_uris(&self, value: Option<&JsonValue>) -> Option<Vec<String>> {
        self.calls.push(format!(
            "redirect_uris {:?}",
            value.map(|value| value.to_string())
        ));
        self.redirect_uris.clone()
    }

    fn request_base_url(&self, request: &RequestParts) -> String {
        self.calls
            .push(format!("base_url path={}", request.uri.path()));
        self.base_url.clone()
    }
}

fn rendered(values: &[JsonValue]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn authorize_call(args: &AuthorizeArgs<'_>) -> String {
    let ephemeral = args
        .ephemeral_dcr_client
        .map(|client| client.client_id.as_str());
    format!(
        "authorize path={} server={} client={} redirect={} state={} challenge={:?} method={:?} response_type={:?} scope={:?} ephemeral={ephemeral:?}",
        args.request.uri.path(),
        args.server.fields.server_id,
        args.client_id,
        args.redirect_uri,
        args.state,
        args.code_challenge,
        args.code_challenge_method,
        args.response_type,
        args.scope,
    )
}

fn exchange_call(args: &TokenArgs<'_>) -> String {
    let path = args.request.uri.path();
    let server = args.server.fields.server_id.as_str();
    let secret = args
        .client_secret
        .map(|secret| secret.expose_secret().as_str());
    format!(
        "exchange path={path} server={server} grant={} code={:?} redirect={:?} client={} secret={secret:?} verifier={:?} refresh={:?} scope={:?} method={:?}",
        args.grant_type,
        args.code,
        args.redirect_uri,
        args.client_id,
        args.code_verifier,
        args.refresh_token,
        args.scope,
        args.client_token_endpoint_auth_method,
    )
}

fn register_call(args: &RegisterArgs<'_>) -> String {
    let grant_types = args.grant_types.map(rendered);
    let response_types = args.response_types.map(rendered);
    format!(
        "register path={} server={} client_name={:?} grant_types={grant_types:?} response_types={response_types:?} method={:?} fallback={} persist={} redirects={:?}",
        args.request.uri.path(),
        args.server.fields.server_id,
        args.client_name,
        args.token_endpoint_auth_method,
        args.fallback_client_id,
        args.persist_credentials,
        args.client_redirect_uris,
    )
}

#[derive(Clone)]
pub(crate) struct FakeAuth {
    pub(crate) calls: Calls,
    pub(crate) failure: Option<AuthFailure>,
    pub(crate) role: Option<String>,
}

impl Default for FakeAuth {
    fn default() -> Self {
        Self {
            calls: Calls::default(),
            failure: None,
            role: None,
        }
    }
}

impl FakeAuth {
    pub(crate) fn with_failure(mut self, failure: AuthFailure) -> Self {
        self.failure = Some(failure);
        self
    }

    pub(crate) fn with_role(mut self, role: Option<String>) -> Self {
        self.role = role;
        self
    }
}

pub(crate) fn principal(role: Option<&str>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert(
        "api_key".to_owned(),
        JsonData::String("sk-test-user".to_owned()),
    );
    if let Some(role) = role {
        fields.insert("user_role".to_owned(), JsonData::String(role.to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the principal builds")
}

impl RouteAuth for FakeAuth {
    fn authenticate(
        &self,
        request: &RequestParts,
        api_key: &str,
        request_data: &RequestData,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AuthFailure>> + Send {
        self.calls.push(format!(
            "authenticate method={} api_key={api_key} data={}",
            request.method,
            serde_json::to_string(request_data).expect("the request data serializes"),
        ));
        ready(
            self.failure
                .clone()
                .map_or(Ok(principal(self.role.as_deref())), Err),
        )
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeSessions {
    pub(crate) server: Option<MCPServer>,
    pub(crate) forbidden: bool,
}

#[derive(Debug, Error)]
pub(crate) enum LookupError {
    #[error("the MCP server was not found")]
    NotFound,
    #[error("the caller may not access this MCP server")]
    Forbidden,
}

impl IntoResponse for LookupError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Forbidden => StatusCode::FORBIDDEN,
        };
        (status, self.to_string()).into_response()
    }
}

impl SessionLookup for FakeSessions {
    type Error = LookupError;

    fn cached_temporary_server_or_404(
        &self,
        _server_id: &str,
        _auth: &UserAPIKeyAuth,
        _client_ip: Option<&str>,
        _registry: &ServerRegistry,
    ) -> impl Future<Output = Result<MCPServer, LookupError>> + Send {
        if self.forbidden {
            return ready(Err(LookupError::Forbidden));
        }
        ready(self.server.clone().ok_or(LookupError::NotFound))
    }
}

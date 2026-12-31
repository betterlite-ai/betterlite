#![cfg(test)]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::types::Config;
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::gateway_dcr::contracts::TOKEN_EXCHANGE_GRANT_TYPE;
use betterlite_mcp::registry::servers::SharedRegistry;
use futures_util::{FutureExt as _, stream};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use rstest::rstest;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use tokio::task::yield_now;
use tokio::time::timeout;
use tower::ServiceExt as _;
use url::Url;

use crate::app::mcp::mount_public;
use crate::app::mcp::oauth_flows::request::take_router;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, router, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

const MASTER: &str = "sk-browser-master";
const SESSION: &str = "/v1/mcp/server/oauth/session";
const AUTHORIZE: &str = "/v1/mcp/server/oauth/docs/authorize";
const TOKEN: &str = "/v1/mcp/server/oauth/docs/token";
const REGISTER: &str = "/v1/mcp/server/oauth/docs/register";
const FORM: &str = "application/x-www-form-urlencoded";
const CLI: &str = "/.well-known/litellm-cli-auth";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const DRAFT: &str = r#"{
    "server_id":"docs","server_name":"docs","transport":"http",
    "url":"https://docs.example.test/mcp","auth_type":"oauth2",
    "authorization_url":"https://idp.example.test/authorize",
    "token_url":"https://idp.example.test/token",
    "credentials":{"client_id":"docs-client"}
}"#;

pub(super) fn config() -> Config {
    let mut settings = empty_config();
    settings.general_settings.master_key = Some(SecretString::from(MASTER));
    settings.general_settings.cipher.signing_key = Some(SecretString::from("browser-salt"));
    settings
}

#[derive(Serialize)]
struct Login {
    login_method: &'static str,
    user_id: &'static str,
    key: &'static str,
    exp: i64,
}

pub(super) fn login(key: &'static str) -> HeaderValue {
    let claims = Login {
        login_method: "sso",
        user_id: "amy",
        key,
        exp: 4_102_444_800,
    };
    let signing = EncodingKey::from_secret(MASTER.as_bytes());
    let token = encode(&Header::new(Algorithm::HS256), &claims, &signing).unwrap();
    HeaderValue::from_str(&format!("token={token}")).unwrap()
}

#[rstest]
#[case::root(Method::GET, "/authorize", StatusCode::UNPROCESSABLE_ENTITY)]
#[case::named(Method::GET, "/docs/authorize", StatusCode::UNPROCESSABLE_ENTITY)]
#[case::aggregate(
    Method::GET,
    "/authorize/mcp-session",
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::describe(Method::GET, "/authorize/flow?flow=missing", StatusCode::BAD_REQUEST)]
#[case::complete(Method::POST, "/authorize/complete", StatusCode::UNPROCESSABLE_ENTITY)]
#[case::callback(Method::GET, "/callback", StatusCode::BAD_REQUEST)]
#[case::register(Method::POST, "/register", StatusCode::OK)]
#[case::register_named(Method::POST, "/docs/register", StatusCode::OK)]
#[case::contract(Method::GET, CLI, StatusCode::OK)]
#[case::session(Method::POST, SESSION, StatusCode::UNAUTHORIZED)]
#[case::manage_authorize(Method::GET, AUTHORIZE, StatusCode::UNAUTHORIZED)]
#[case::manage_token(Method::POST, TOKEN, StatusCode::UNAUTHORIZED)]
#[case::manage_register(Method::POST, REGISTER, StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn public_mount_answers_each_path_with_its_own_auth_policy(
    #[case] method: Method,
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let state = state_for(&config());
    let app = mount_public(Router::new(), &state);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "gateway.test")
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
}

#[tokio::test]
async fn browser_and_root_merge_with_one_server_parameter() {
    let state = state_for(&config());
    let mcp = McpState::shared(&state);
    let root = take_router(&mcp.oauth).unwrap();
    let app = root.merge(super::router(&mcp, &state));
    let token = Request::post("/docs/token")
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(token).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let register = Request::post("/docs/register")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let reply = app.oneshot(register).await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let bytes = to_bytes(reply.into_body(), 4096).await.unwrap();
    let client: Client = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(client.client_id, "docs");
}

#[derive(Deserialize)]
struct Client {
    client_id: String,
}

#[rstest]
#[case::authorize(Method::GET, AUTHORIZE, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::token(Method::POST, TOKEN, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::register(Method::POST, REGISTER, StatusCode::UNAUTHORIZED)]
#[case::session(Method::POST, SESSION, StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn only_browser_navigation_accepts_the_cookie_in_place_of_a_key(
    #[case] method: Method,
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, login(MASTER))
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
}

#[derive(Deserialize)]
struct Denial {
    error: AuthError,
}

#[derive(Deserialize)]
struct AuthError {
    message: String,
    #[serde(rename = "type")]
    kind: String,
    code: String,
    param: Option<String>,
}

#[tokio::test]
async fn provider_header_alone_returns_the_builders_auth_error() {
    let state = state_for(&config());
    let request = Request::get(AUTHORIZE)
        .header("api-key", MASTER)
        .header("x-api-key", MASTER)
        .header("x-goog-api-key", MASTER)
        .header("ocp-apim-subscription-key", MASTER)
        .body(Body::empty())
        .unwrap();
    let response = mount_public(Router::new(), &state)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let denial: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        denial.error.message,
        "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix."
    );
    assert_eq!(denial.error.kind, "auth_error");
    assert_eq!(denial.error.code, "401");
    assert_eq!(denial.error.param.as_deref(), Some("None"));
}

#[tokio::test]
async fn a_key_created_session_is_visible_to_cookie_authorization() {
    let state = state_for(&config());
    let app = mount_public(Router::new(), &state);
    let create = Request::post(SESSION)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(DRAFT))
        .unwrap();
    let created = app.clone().oneshot(create).await.unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let mcp = McpState::shared(&state);
    let cached = mcp
        .tokens
        .sessions
        .get_cached_temporary_server("docs")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cached.fields.server_name.as_deref(), Some("docs"));
    let request = Request::get(format!("{AUTHORIZE}?redirect_uri=http://localhost/cb"))
        .header(header::HOST, "gateway.test")
        .header(header::COOKIE, login(MASTER))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    let target = location(&response);
    assert_eq!(target.host_str(), Some("idp.example.test"));
    assert!(
        target
            .query_pairs()
            .any(|(key, value)| key == "client_id" && value == "docs-client")
    );
}

#[tokio::test(start_paused = true)]
async fn stalled_session_upload_times_out_during_key_auth() {
    let state = state_for(&config());
    let app = mount_public(Router::new(), &state);
    let request = Request::post(SESSION)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from_stream(stream::pending::<
            Result<Bytes, Infallible>,
        >()))
        .unwrap();
    let response = timeout(Duration::from_secs(31), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let denial: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(denial.error.code, "408");
    assert_eq!(denial.error.kind, "invalid_request_error");
    assert_eq!(denial.error.message, "request timed out");
    assert_eq!(denial.error.param, None);
}

fn location(response: &Response) -> Url {
    let header = response.headers().get(header::LOCATION).unwrap();
    Url::parse(header.to_str().unwrap()).unwrap()
}

#[derive(Deserialize)]
struct Registration {
    grant_types: Vec<String>,
    redirect_uris: Vec<String>,
}

#[derive(Deserialize)]
struct Contract {
    issuer: String,
    grant_types_supported: Vec<String>,
}

#[tokio::test]
async fn native_registration_and_discovery_advertise_the_same_exchange_grant() {
    let db = AgentDatabase::start().await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let mut settings = config();
    settings.sections.auth_backend_dispatch.enable_jwt_auth.0 = true;
    settings.sections.mcp_redirect_trust.native_redirect_uris = "myapp://host/oauth/*".to_owned();
    let state = state_over(&settings, Some(stores));
    let app = mount_public(Router::new(), &state);
    let request = Request::post("/register")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"redirect_uris":["myapp://host/oauth/callback"]}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let registered: Registration = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(registered.redirect_uris, ["myapp://host/oauth/callback"]);
    assert!(
        registered
            .grant_types
            .iter()
            .any(|grant| grant == TOKEN_EXCHANGE_GRANT_TYPE)
    );
    let discovery = Request::get(CLI)
        .header(header::HOST, "gateway.test")
        .body(Body::empty())
        .unwrap();
    let document = app.oneshot(discovery).await.unwrap();
    let payload = to_bytes(document.into_body(), 8192).await.unwrap();
    let contract: Contract = serde_json::from_slice(&payload).unwrap();
    assert_eq!(contract.issuer, "http://gateway.test");
    assert_eq!(contract.grant_types_supported, registered.grant_types);
    drop(state);
    db.close().await;
}

#[rstest]
#[case::trusted("10.2.3.4:80", "https://public.test")]
#[case::untrusted("192.0.2.3:80", "http://gateway.test")]
#[tokio::test]
async fn discovery_honors_only_configured_ingress(#[case] peer: &str, #[case] expected: &str) {
    let mut settings = config();
    let network = &mut settings.sections.trusted_network;
    network.use_x_forwarded_for = true;
    network.mcp_trusted_proxy_ranges = Some(vec!["10.0.0.0/8".to_owned()]);
    let state = state_for(&settings);
    let request = Request::get(CLI)
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
        .header(header::HOST, "gateway.test")
        .header("x-forwarded-host", "public.test")
        .header("x-forwarded-proto", "https")
        .body(Body::empty())
        .unwrap();
    let reply = mount_public(Router::new(), &state)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = to_bytes(reply.into_body(), 8192).await.unwrap();
    let contract: Contract = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(contract.issuer, expected);
    assert_eq!(
        contract.grant_types_supported,
        ["authorization_code", "refresh_token"]
    );
}

async fn configured_browser() -> Router {
    let mut settings = config();
    let trust = &mut settings.sections.mcp_redirect_trust;
    trust.trusted_origins = "app.example.com".to_owned();
    trust.native_redirect_uris = "myapp://host/oauth/*".to_owned();
    let network = &mut settings.sections.trusted_network;
    network.use_x_forwarded_for = true;
    network.mcp_trusted_proxy_ranges = Some(vec!["10.0.0.0/8".to_owned()]);
    let state = state_for(&settings);
    let mcp = McpState::shared(&state);
    let data = r#"{"docs":{
        "url":"https://docs.example.test/mcp","transport":"http",
        "auth_type":"oauth2","client_id":"docs-client",
        "authorization_url":"https://idp.example.test/authorize",
        "token_url":"https://idp.example.test/token"
    }}"#;
    let servers = serde_json::from_str(data).unwrap();
    mcp.core
        .registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    mount_public(Router::new(), &state)
}

async fn start_authorization(app: &Router, redirect: &str) -> Response {
    let query = format!("state=original&code_challenge={CHALLENGE}&code_challenge_method=S256");
    let request = Request::get(format!("/docs/authorize?redirect_uri={redirect}&{query}"))
        .extension(ConnectInfo("10.2.3.4:80".parse::<SocketAddr>().unwrap()))
        .header(header::HOST, "gateway.test")
        .header("x-forwarded-host", "public.test")
        .header("x-forwarded-proto", "https")
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

async fn return_from_idp(app: &Router, redirect: Response, peer: &str) -> Response {
    let target = location(&redirect);
    let (_, relay) = target
        .query_pairs()
        .find(|(name, _)| name == "state")
        .unwrap();
    let cookie = redirect.headers()[header::SET_COOKIE].to_str().unwrap();
    let (pair, _) = cookie.split_once(';').unwrap();
    let request = Request::get(format!("/callback?state={relay}&code=issued"))
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
        .header(header::HOST, "gateway.test")
        .header("x-forwarded-host", "public.test")
        .header("x-forwarded-proto", "https")
        .header(header::COOKIE, pair)
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

#[rstest]
#[case::https("https://app.example.com/cb")]
#[case::native("myapp://host/oauth/callback")]
#[case::same_origin("https://public.test/cb")]
#[tokio::test]
async fn callback_uses_the_same_trust_and_sealed_state_as_authorize(#[case] redirect: &str) {
    let app = configured_browser().await;
    let start = start_authorization(&app, redirect).await;
    assert_eq!(start.status(), StatusCode::TEMPORARY_REDIRECT);
    let target = location(&start);
    assert_eq!(target.host_str(), Some("idp.example.test"));
    assert!(
        target
            .query_pairs()
            .any(|(name, value)| name == "redirect_uri" && value == "https://public.test/callback")
    );
    let reply = return_from_idp(&app, start, "10.2.3.4:80").await;
    assert_eq!(reply.status(), StatusCode::FOUND);
    assert_eq!(
        location(&reply).as_str(),
        format!("{redirect}?code=issued&state=original")
    );
}

#[derive(Deserialize)]
struct BadRedirect {
    detail: RedirectError,
}

#[derive(Deserialize)]
struct RedirectError {
    error: String,
    error_description: String,
    redirect_uri: String,
    hint: String,
}

#[tokio::test]
async fn callback_rechecks_the_current_peer_before_returning_a_code() {
    let app = configured_browser().await;
    let redirect = "https://public.test/cb";
    let start = start_authorization(&app, redirect).await;
    assert_eq!(start.status(), StatusCode::TEMPORARY_REDIRECT);
    let reply = return_from_idp(&app, start, "192.0.2.3:80").await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert!(!reply.headers().contains_key(header::LOCATION));
    let bytes = to_bytes(reply.into_body(), 8192).await.unwrap();
    let rejection: BadRedirect = serde_json::from_slice(&bytes).unwrap();
    let detail = rejection.detail;
    assert_eq!(detail.error, "invalid_request");
    assert_eq!(detail.redirect_uri, redirect);
    assert!(detail.error_description.contains("scheme:"));
    assert!(detail.error_description.contains("host/port:"));
    assert!(!detail.error_description.contains("gateway.test"));
    assert!(!detail.hint.is_empty());
}

async fn register_client(app: &Router) -> Client {
    let registration = Request::post("/register")
        .header(header::HOST, "gateway.test")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"redirect_uris":["https://app.example.com/cb"]}"#,
        ))
        .unwrap();
    let registered = app.clone().oneshot(registration).await.unwrap();
    assert_eq!(registered.status(), StatusCode::CREATED);
    let bytes = to_bytes(registered.into_body(), 8192).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn start_connect(app: &Router, resource: &str) -> (String, String) {
    let client = register_client(app).await;
    let mut endpoint = Url::parse("http://gateway.test/authorize/mcp-session").unwrap();
    endpoint.query_pairs_mut().extend_pairs([
        ("client_id", client.client_id.as_str()),
        ("redirect_uri", "https://app.example.com/cb"),
        ("state", "original"),
        ("response_type", "code"),
        ("code_challenge", CHALLENGE),
        ("code_challenge_method", "S256"),
        ("resource", resource),
    ]);
    let session = login("ui-session");
    let request = Request::get(endpoint.as_str())
        .header(header::HOST, "gateway.test")
        .header(header::COOKIE, &session)
        .body(Body::empty())
        .unwrap();
    let reply = app.clone().oneshot(request).await.unwrap();
    assert_eq!(reply.status(), StatusCode::SEE_OTHER);
    let target = location(&reply);
    assert_eq!(target.path(), "/ui/connect");
    let (_, handle) = target
        .query_pairs()
        .find(|(key, _)| key == "connect_flow")
        .unwrap();
    let cookie = reply.headers()[header::SET_COOKIE].to_str().unwrap();
    let (pair, _) = cookie.split_once(';').unwrap();
    (
        handle.into_owned(),
        format!("{}; {pair}", session.to_str().unwrap()),
    )
}

#[derive(Deserialize)]
struct Connect {
    state: String,
    client_origin: String,
}

#[tokio::test]
async fn cookie_only_connect_flow_can_be_read_and_completed_once() {
    let state = state_for(&config());
    let app = mount_public(Router::new(), &state);
    let (handle, cookies) = start_connect(&app, "http://gateway.test/mcp").await;
    let read = Request::get(format!("/authorize/flow?flow={handle}"))
        .header(header::HOST, "gateway.test")
        .header(header::COOKIE, cookies.as_str())
        .body(Body::empty())
        .unwrap();
    let status = app.clone().oneshot(read).await.unwrap();
    assert_eq!(status.status(), StatusCode::OK);
    let bytes = to_bytes(status.into_body(), 4096).await.unwrap();
    let flow: Connect = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(flow.state, "unscoped");
    assert_eq!(flow.client_origin, "https://app.example.com");
    let finish = || {
        Request::post("/authorize/complete")
            .header(header::HOST, "gateway.test")
            .header(header::COOKIE, cookies.as_str())
            .header(header::CONTENT_TYPE, FORM)
            .body(Body::from(format!("flow={handle}&decision=approve")))
            .unwrap()
    };
    let grant = app.clone().oneshot(finish()).await.unwrap();
    assert_eq!(grant.status(), StatusCode::SEE_OTHER);
    let callback = location(&grant);
    assert_eq!(callback.host_str(), Some("app.example.com"));
    assert!(
        callback
            .query_pairs()
            .any(|(key, value)| key == "code" && !value.is_empty())
    );
    let replay = app.oneshot(finish()).await.unwrap();
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    assert!(!replay.headers().contains_key(header::LOCATION));
}

struct ScopedFlow {
    app: Router,
    handle: String,
    cookies: String,
}

impl ScopedFlow {
    async fn start(state: &Arc<ServerState>) -> Self {
        let mcp = McpState::shared(state);
        let data = r#"{"docs":{
            "url":"https://docs.example.test/mcp","transport":"http",
            "auth_type":"oauth2","oauth2_flow":"authorization_code",
            "client_id":"docs-client","allow_all_keys":true,
            "authorization_url":"https://idp.example.test/authorize",
            "token_url":"https://idp.example.test/token"
        }}"#;
        let servers = serde_json::from_str(data).unwrap();
        mcp.core
            .registry
            .load_servers_from_config(&servers, None)
            .await
            .unwrap();
        let app = mount_public(Router::new(), state);
        let (handle, cookies) = start_connect(&app, "http://gateway.test/docs/mcp").await;
        Self {
            app,
            handle,
            cookies,
        }
    }

    async fn describe(&self) -> Response {
        let request = Request::get(format!("/authorize/flow?flow={}", self.handle))
            .header(header::HOST, "gateway.test")
            .header(header::COOKIE, self.cookies.as_str())
            .body(Body::empty())
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    async fn complete(&self) -> Response {
        let request = Request::post("/authorize/complete")
            .header(header::HOST, "gateway.test")
            .header(header::COOKIE, self.cookies.as_str())
            .header(header::CONTENT_TYPE, FORM)
            .body(Body::from(format!("flow={}&decision=approve", self.handle)))
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }
}

#[derive(Deserialize)]
struct ReloadFailure {
    detail: String,
}

async fn assert_reload_failure(reply: Response, status: StatusCode, detail: &str) {
    assert_eq!(reply.status(), status);
    assert!(!reply.headers().contains_key(header::LOCATION));
    let bytes = to_bytes(reply.into_body(), 4096).await.unwrap();
    let failure: ReloadFailure = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(failure.detail, detail);
}

#[tokio::test]
async fn scoped_flow_propagates_database_outage_on_read_and_approval() {
    let db = AgentDatabase::start().await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config(), Some(stores));
    let flow = ScopedFlow::start(&state).await;
    db.store().pool.unwrap().close();
    assert_reload_failure(
        flow.describe().await,
        StatusCode::SERVICE_UNAVAILABLE,
        TRANSIENT_MESSAGE,
    )
    .await;
    assert_reload_failure(
        flow.complete().await,
        StatusCode::SERVICE_UNAVAILABLE,
        TRANSIENT_MESSAGE,
    )
    .await;
    drop(flow);
    drop(state);
    db.close().await;
}

#[tokio::test]
async fn scoped_flow_preserves_missing_database_status_and_detail() {
    let state = state_for(&config());
    let flow = ScopedFlow::start(&state).await;
    assert_reload_failure(
        flow.describe().await,
        StatusCode::INTERNAL_SERVER_ERROR,
        "Server misconfigured: no database connection",
    )
    .await;
}

#[tokio::test]
async fn a_denied_user_sees_a_stale_flow() {
    let db = AgentDatabase::start().await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config(), Some(stores));
    let flow = ScopedFlow::start(&state).await;
    let reply = flow.describe().await;
    assert_eq!(reply.status(), StatusCode::OK);
    let bytes = to_bytes(reply.into_body(), 4096).await.unwrap();
    let description: Connect = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(description.state, "stale");
    assert_eq!(flow.complete().await.status(), StatusCode::BAD_REQUEST);
    drop(flow);
    drop(state);
    db.close().await;
}

#[tokio::test]
async fn queued_registry_writer_proceeds_during_user_reload() {
    let db = AgentDatabase::start().await;
    db.run(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('amy','proxy_admin')"#)
        .await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config(), Some(stores));
    let flow = ScopedFlow::start(&state).await;
    let mcp = McpState::shared(&state);
    let pool = db.store().pool.unwrap();
    let connections = (pool.get().await.unwrap(), pool.get().await.unwrap());
    let mut request = pin!(flow.describe());
    timeout(Duration::from_secs(5), async {
        while pool.status().waiting == 0 {
            assert!(request.as_mut().now_or_never().is_none());
            yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_writer_ready(&mcp.core.registry.servers);
    drop(connections);
    let reply = request.await;
    assert_eq!(reply.status(), StatusCode::OK);
    let bytes = to_bytes(reply.into_body(), 4096).await.unwrap();
    let description: Connect = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(description.state, "interactive");
    drop(mcp);
    drop(state);
    db.close().await;
}

fn assert_writer_ready(registry: &SharedRegistry) {
    let reader = registry.try_read().unwrap();
    let mut writer = pin!(registry.write());
    assert!(writer.as_mut().now_or_never().is_none());
    drop(reader);
    // Only the test reader can delay this writer, even while the database is blocked.
    drop(writer.as_mut().now_or_never().unwrap());
}

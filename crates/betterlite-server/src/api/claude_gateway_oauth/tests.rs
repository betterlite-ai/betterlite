#![cfg(test)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_auth::session_token_codec::TypedValue;
use betterlite_auth::session_token_codec::decode_session_token;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_management::cli_login_flow::cache::{Local, Stores};
use betterlite_server_management::cli_login_flow::error::LoginError;
use betterlite_server_management::cli_login_flow::{self, Login, decode_cli_flow};
use betterlite_server_management::config_override_support::environment::EnvironmentBatch;
use betterlite_server_management::sso_login_entry::state::SharedEntropy;
use betterlite_server_management::sso_pkce::VerifierEntropy;
use betterlite_server_management::sso_settings_routes::state::SsoEnvironment as _;
use chrono::DateTime;
use futures_util::future::join_all;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::error::Error as _;
use std::iter::repeat_with;
use std::sync::Arc;
use tower::ServiceExt as _;

use super::{Gateway, GatewayDependencies, GatewayError, mount};
use crate::app::management::memory_sso::generation;
use crate::routes::tests::{router, state_for};

const DISCOVERY: &str = "/claude_code_gateway/.well-known/oauth-authorization-server";
const DEVICE: &str = "/claude_code_gateway/oauth/device_authorization";
const TOKEN: &str = "/claude_code_gateway/oauth/token";
const GRANT: &str = "grant_type=urn:ietf:params:oauth:grant-type:device_code";
const ID: &str = "cli-abcdefghijkl";
const SESSION: &str = r#"{"user_id":"alice","user_role":"internal_user","models":["private"],"teams":["blue","red"],"team_details":[{"team_id":"red","team_models":["red-only"]},{"team_id":"blue","team_alias":"Blue","team_models":["public"],"team_model_aliases":{"fast":"public"}}]}"#;
const EXPIRED: &str = r#"{"error":"expired_token"}"#;

fn config(settings: &str) -> Config {
    let lookup = BTreeMap::from([("CLI_JWT_EXPIRATION_HOURS".to_owned(), "3".to_owned())]);
    ConfigLoader { lookup }
        .load(&format!(
            "general_settings:\n  master_key: sk-gateway-test\n  {settings}\n"
        ))
        .unwrap()
}

async fn application(settings: &str) -> Router {
    let server = state_for(&config(settings));
    generation::load(&server).await.unwrap();
    router(server, Router::new(), Router::new())
}

fn form_request(method: &str, path: &str, content_type: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "gateway.example")
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn send_response(app: &Router, request: Request<Body>, status: u16) -> String {
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), status);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn send(app: &Router, path: &str, body: &str, status: u16) -> String {
    let method = if path == DISCOVERY { "GET" } else { "POST" };
    let request = form_request(method, path, "application/x-www-form-urlencoded", body);
    send_response(app, request, status).await
}

#[rstest]
#[case::metadata(DISCOVERY)]
#[case::authorization(DEVICE)]
#[case::token(TOKEN)]
#[tokio::test]
async fn gateway_disabled_404(#[case] path: &str) {
    let app = application("").await;
    assert_eq!(
        send(&app, path, "grant_type=refresh_token", 404).await,
        r#"{"error":"not_found"}"#
    );
}

#[rstest]
#[case::head_enabled("enable_claude_code_gateway: true", "HEAD")]
#[case::head_disabled("", "HEAD")]
#[case::post_enabled("enable_claude_code_gateway: true", "POST")]
#[case::post_disabled("", "POST")]
#[tokio::test]
async fn discovery_rejects_unsupported_methods(#[case] settings: &str, #[case] method: &str) {
    let app = application(settings).await;
    let request = Request::builder()
        .method(method)
        .uri(DISCOVERY)
        .header(header::HOST, "gateway.example")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[header::ALLOW], "GET");
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    if method != "HEAD" {
        let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(bytes.as_ref(), br#"{"detail":"Method Not Allowed"}"#);
    }
}

#[rstest]
#[case::metadata(DISCOVERY, "GET")]
#[case::authorization(DEVICE, "POST")]
#[case::token(TOKEN, "POST")]
#[tokio::test]
async fn trailing_slash_not_redirected(#[case] path: &str, #[case] method: &str) {
    let app = application("enable_claude_code_gateway: true").await;
    let request = Request::builder()
        .method(method)
        .uri(format!("{path}/"))
        .header(header::HOST, "gateway.example")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response.headers().get(header::LOCATION).is_none());
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(bytes.as_ref(), br#"{"detail":"Not Found"}"#);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceResponse {
    device_code: SecretString,
    user_code: SecretString,
    verification_uri: String,
    verification_uri_complete: Option<SecretString>,
    expires_in: u32,
    interval: u32,
}

#[rstest]
#[case::with_prefill(true)]
#[case::without_prefill(false)]
#[tokio::test]
async fn device_authorization(#[case] prefill: bool) {
    let app = application(&format!(
        "enable_claude_code_gateway: true\n  allow_cli_sso_verification_uri_complete: {prefill}"
    ))
    .await;
    let body = send(&app, DEVICE, "", 200).await;
    let device: DeviceResponse = serde_json::from_str(&body).unwrap();
    let (id, secret) = device.device_code.expose_secret().split_once('.').unwrap();
    assert_eq!(id.strip_prefix("cli-").unwrap().len(), 32);
    assert_eq!(secret.len(), 43);
    let code = device.user_code.expose_secret();
    assert_eq!(code.len(), 9);
    assert_eq!(code.chars().nth(4), Some('-'));
    assert_eq!(device.expires_in, 600);
    assert_eq!(device.interval, 5);
    let uri = format!("http://gateway.example/sso/key/generate?source=litellm-cli&key={id}");
    assert_eq!(device.verification_uri, uri);
    let complete = prefill.then(|| format!("{uri}&user_code={code}"));
    assert_eq!(
        device
            .verification_uri_complete
            .as_ref()
            .map(ExposeSecret::expose_secret),
        complete.as_deref()
    );
    assert_eq!(body.contains("verification_uri_complete"), prefill);
    let form = format!("{GRANT}&device_code={id}.{secret}");
    assert_eq!(
        send(&app, TOKEN, &form, 400).await,
        r#"{"error":"authorization_pending"}"#
    );
    let wrong = format!("{form}.more");
    assert_eq!(send(&app, TOKEN, &wrong, 400).await, EXPIRED);
}

#[rstest]
#[case::metadata(DISCOVERY, 200)]
#[case::authorization(DEVICE, 200)]
#[case::exchange(TOKEN, 401)]
#[tokio::test]
async fn route_aliases(#[case] path: &str, #[case] status: u16) {
    let app = application("enable_claude_code_gateway: true").await;
    let body = send(&app, path, "grant_type=refresh_token", status).await;
    match path {
        DISCOVERY => assert_eq!(
            body,
            r#"{"issuer":"http://gateway.example/claude_code_gateway","device_authorization_endpoint":"http://gateway.example/claude_code_gateway/oauth/device_authorization","token_endpoint":"http://gateway.example/claude_code_gateway/oauth/token","grant_types_supported":["urn:ietf:params:oauth:grant-type:device_code","refresh_token"]}"#
        ),
        DEVICE => assert!(body.contains("device_code")),
        _ => assert_eq!(
            body,
            r#"{"error":"invalid_grant","error_description":"This gateway does not issue refresh tokens; sign in again"}"#
        ),
    }
}

#[rstest]
#[case::unsupported("grant_type=password", "password")]
#[case::missing("", "None")]
#[case::duplicate("grant_type=refresh_token&grant_type=other", "other")]
#[tokio::test]
async fn unauthenticated_route_contract(#[case] body: &str, #[case] expected: &str) {
    let app = application("enable_claude_code_gateway: true").await;
    assert_eq!(
        send(&app, TOKEN, body, 400).await,
        format!(
            r#"{{"error":"unsupported_grant_type","error_description":"Unsupported grant_type: {expected}"}}"#
        )
    );
}

#[rstest]
#[case::defaults("{}", &[], Ok((false, false, 24)))]
#[case::gateway_enabled("{enable_claude_code_gateway: true}", &[], Ok((true, false, 24)))]
#[case::forwarded_for("{use_x_forwarded_for: true}", &[], Ok((false, true, 24)))]
#[case::explicit_off("{enable_claude_code_gateway: false, use_x_forwarded_for: false}", &[], Ok((false, false, 24)))]
#[case::nulls("{enable_claude_code_gateway: null, use_x_forwarded_for: null}", &[], Ok((false, false, 24)))]
#[case::invalid_gateway("{enable_claude_code_gateway: bad}", &[], Err("invalid_scalar"))]
#[case::invalid_forwarded("{use_x_forwarded_for: bad}", &[], Err("yaml"))]
#[case::unknown_key("{enable_claude_code_gateway: true, use_x_forwarded_for: true, gateway_typo: true}", &[], Err("unsupported_key"))]
#[case::hours("{}", &[("CLI_JWT_EXPIRATION_HOURS", "0")], Ok((false, false, 0)))]
#[case::legacy_hours("{}", &[("LITELLM_CLI_JWT_EXPIRATION_HOURS", "5")], Ok((false, false, 5)))]
#[case::primary_wins("{}", &[("CLI_JWT_EXPIRATION_HOURS", "3"), ("LITELLM_CLI_JWT_EXPIRATION_HOURS", "5")], Ok((false, false, 3)))]
#[case::fallback("{}", &[("CLI_JWT_EXPIRATION_HOURS", ""), ("LITELLM_CLI_JWT_EXPIRATION_HOURS", "2")], Ok((false, false, 2)))]
#[case::both_empty("{}", &[("CLI_JWT_EXPIRATION_HOURS", ""), ("LITELLM_CLI_JWT_EXPIRATION_HOURS", "")], Ok((false, false, 24)))]
#[case::invalid_primary("{}", &[("CLI_JWT_EXPIRATION_HOURS", "bad"), ("LITELLM_CLI_JWT_EXPIRATION_HOURS", "2")], Err("environment"))]
#[case::invalid_legacy("{}", &[("LITELLM_CLI_JWT_EXPIRATION_HOURS", "bad")], Err("environment"))]
fn loads_settings(
    #[case] general: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: Result<(bool, bool, i64), &str>,
) {
    let lookup: BTreeMap<_, _> = environment
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    let result = ConfigLoader { lookup }.load(&format!("general_settings: {general}"));
    let actual = result
        .map(|config| {
            (
                config.sections.claude_gateway_policy.enabled,
                config.sections.cli_login_flow.use_x_forwarded_for,
                config.sections.session_token_codec.cli_expiration_hours,
            )
        })
        .map_err(|error| error.category());
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn yaml_proxy_base_url() {
    let loaded = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(concat!(
        "general_settings:\n",
        "  master_key: sk-gateway-test\n",
        "  enable_claude_code_gateway: true\n",
        "  allow_cli_sso_verification_uri_complete: true\n",
        "environment_variables:\n",
        "  PROXY_BASE_URL: https://front.example/root/\n",
    ))
    .unwrap();
    let server = state_for(&loaded);
    generation::load(&server).await.unwrap();
    let app = router(server, Router::new(), Router::new());
    assert_eq!(
        send(&app, DISCOVERY, "", 200).await,
        r#"{"issuer":"https://front.example/root/claude_code_gateway","device_authorization_endpoint":"https://front.example/root/claude_code_gateway/oauth/device_authorization","token_endpoint":"https://front.example/root/claude_code_gateway/oauth/token","grant_types_supported":["urn:ietf:params:oauth:grant-type:device_code","refresh_token"]}"#
    );
    let device: DeviceResponse = serde_json::from_str(&send(&app, DEVICE, "", 200).await).unwrap();
    let id = device
        .device_code
        .expose_secret()
        .split_once('.')
        .unwrap()
        .0;
    let base = format!("https://front.example/root/sso/key/generate?source=litellm-cli&key={id}");
    assert_eq!(device.verification_uri, base);
    let complete = format!("{base}&user_code={}", device.user_code.expose_secret());
    assert_eq!(
        device
            .verification_uri_complete
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some(complete.as_str())
    );
}

#[tokio::test]
async fn proxy_base_url_overlay_refreshes_urls() {
    let loaded =
        config("enable_claude_code_gateway: true\n  allow_cli_sso_verification_uri_complete: true");
    let server = state_for(&loaded);
    generation::load(&server).await.unwrap();
    let app = router(Arc::clone(&server), Router::new(), Router::new());
    let sso = server.shared.sso.get().unwrap();
    sso.environment.apply(&EnvironmentBatch {
        changes: BTreeMap::from([(
            "PROXY_BASE_URL".to_owned(),
            Some("https://refreshed.example/root/".to_owned()),
        )]),
    });
    assert_eq!(
        send(&app, DISCOVERY, "", 200).await,
        r#"{"issuer":"https://refreshed.example/root/claude_code_gateway","device_authorization_endpoint":"https://refreshed.example/root/claude_code_gateway/oauth/device_authorization","token_endpoint":"https://refreshed.example/root/claude_code_gateway/oauth/token","grant_types_supported":["urn:ietf:params:oauth:grant-type:device_code","refresh_token"]}"#
    );
    let device: DeviceResponse = serde_json::from_str(&send(&app, DEVICE, "", 200).await).unwrap();
    let id = device
        .device_code
        .expose_secret()
        .split_once('.')
        .unwrap()
        .0;
    let base =
        format!("https://refreshed.example/root/sso/key/generate?source=litellm-cli&key={id}");
    assert_eq!(device.verification_uri, base);
    let complete = format!("{base}&user_code={}", device.user_code.expose_secret());
    assert_eq!(
        device
            .verification_uri_complete
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some(complete.as_str())
    );
}

#[rstest]
#[case::missing(GRANT)]
#[case::empty("grant_type=urn:ietf:params:oauth:grant-type:device_code&device_code=")]
#[tokio::test]
async fn requires_device_code(#[case] form: &str) {
    let app = application("enable_claude_code_gateway: true").await;
    assert_eq!(
        send(&app, TOKEN, form, 400).await,
        r#"{"error":"invalid_request","error_description":"device_code is required"}"#
    );
}

#[rstest]
#[case::expired("cli-abcdefghijkl.poll")]
#[case::invalid("bad")]
#[case::legacy("sk-legacy.poll")]
#[case::empty_id(".poll")]
#[case::unsafe_id("cli-1234567/abcd.poll")]
#[tokio::test]
async fn expired_device_code(#[case] code: &str) {
    let app = application("enable_claude_code_gateway: true").await;
    assert_eq!(
        send(&app, TOKEN, &format!("{GRANT}&device_code={code}"), 400).await,
        EXPIRED
    );
}

struct Harness {
    app: Router,
    stores: Stores,
    state: Arc<Gateway>,
}

#[derive(Clone, Copy)]
enum Backend {
    Local,
    Redis,
}

async fn fixture(backend: Backend, session: &str, flags: (bool, bool)) -> Harness {
    fixture_with_entropy(backend, session, flags, SharedEntropy::default()).await
}

fn fixture_stores(backend: Backend) -> Stores {
    let memory = Local::from_clock(Arc::new(|| DateTime::UNIX_EPOCH)).unwrap();
    match backend {
        Backend::Local => Stores {
            local: Some(memory),
            redis: None,
        },
        Backend::Redis => Stores {
            local: None,
            redis: Some(memory),
        },
    }
}

async fn fixture_with_entropy(
    backend: Backend,
    session: &str,
    flags: (bool, bool),
    entropy: SharedEntropy,
) -> Harness {
    let loaded = config("enable_claude_code_gateway: true");
    let stores = fixture_stores(backend);
    let mut record = decode_cli_flow(br#"{"poll_secret_hash":""}"#).unwrap();
    record.poll_secret_hash = hash_token("poll");
    record.session_data = serde_json::from_str(session).unwrap();
    (record.sso_complete, record.user_code_verified) = flags;
    stores.save(ID, &record).await.unwrap();
    let login = Login {
        stores: stores.clone(),
        settings: loaded.sections.cli_login_flow,
        urls: CustomUrls::default(),
        entropy: entropy.clone(),
    };
    let state = Arc::new(Gateway::new(
        &loaded,
        GatewayDependencies {
            urls: Arc::new(|| Ok::<CustomUrls, ConfigError>(CustomUrls::default())),
            public: Some(cli_login_flow::routes(login)),
            stores: stores.clone(),
            entropy,
        },
        Arc::new(|| DateTime::UNIX_EPOCH),
    ));
    Harness {
        app: mount(Arc::clone(&state)),
        stores,
        state,
    }
}

async fn exchange(app: &Router, secret: &str, status: u16) -> String {
    let form = format!("{GRANT}&device_code={ID}.{secret}");
    send(app, TOKEN, &form, status).await
}

#[rstest]
#[case::no_browser((false,true))]
#[case::no_code((true,false))]
#[case::neither((false,false))]
#[tokio::test]
async fn authorization_pending(#[case] flags: (bool, bool)) {
    let harness = fixture(Backend::Redis, SESSION, flags).await;
    assert_eq!(
        exchange(&harness.app, "poll", 400).await,
        r#"{"error":"authorization_pending"}"#
    );
    harness.stores.load(ID).await.unwrap();
}

#[tokio::test]
async fn wrong_poll_secret() {
    let harness = fixture(Backend::Redis, SESSION, (true, true)).await;
    assert_eq!(exchange(&harness.app, "poll.bad", 400).await, EXPIRED);
    harness.stores.load(ID).await.unwrap();
    exchange(&harness.app, "poll", 200).await;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenResponse {
    access_token: SecretString,
    token_type: String,
    expires_in: i64,
}

#[rstest]
#[case::team(SESSION, true)]
#[case::personal(
    r#"{"user_id":"alice","user_role":"internal_user","models":["private"]}"#,
    false
)]
#[tokio::test]
async fn device_code_single_use(#[case] session: &str, #[case] team: bool) {
    let harness = fixture(Backend::Redis, session, (true, true)).await;
    let replay = harness.stores.load(ID).await.unwrap();
    let body = exchange(&harness.app, "poll", 200).await;
    let access: TokenResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(access.token_type, "Bearer");
    assert_eq!(access.expires_in, 10_800);
    let claims = decode_session_token(
        &harness.state.codec.cipher,
        access.access_token.expose_secret().as_bytes(),
    )
    .unwrap();
    assert_authority(&claims, team);
    assert!(matches!(
        harness.stores.load(ID).await,
        Err(LoginError::Expired)
    ));
    assert_eq!(exchange(&harness.app, "poll", 400).await, EXPIRED);
    harness.stores.save(ID, &replay).await.unwrap();
    assert_eq!(exchange(&harness.app, "poll", 400).await, EXPIRED);
    harness.stores.load(ID).await.unwrap();
}

fn assert_authority(claims: &TypedValue, team: bool) {
    assert_eq!(claims["user_id"], JsonData::String("alice".to_owned()));
    assert_eq!(
        claims["user_role"],
        JsonData::String("internal_user".to_owned())
    );
    assert_eq!(
        claims["expires"],
        JsonData::String("1970-01-01T03:00:00.000+00:00".to_owned())
    );
    assert!(!claims.contains_key("max_budget"));
    if team {
        assert_eq!(claims["team_id"], JsonData::String("blue".to_owned()));
        assert_eq!(claims["team_alias"], JsonData::String("Blue".to_owned()));
        assert_eq!(claims["models"], JsonData::Array(Vec::new()));
        assert_eq!(
            claims["team_models"],
            serde_json::from_str::<JsonData>(r#"["public"]"#).unwrap()
        );
        assert_eq!(
            claims["team_model_aliases"],
            serde_json::from_str::<JsonData>(r#"{"fast":"public"}"#).unwrap()
        );
    } else {
        assert!(!claims.contains_key("team_id"));
        assert_eq!(
            claims["models"],
            serde_json::from_str::<JsonData>(r#"["private"]"#).unwrap()
        );
    }
}

#[rstest]
#[case::missing_session("null")]
#[case::missing_user(r#"{"user_role":"internal_user"}"#)]
#[case::missing_role(r#"{"user_id":"alice"}"#)]
#[case::invalid_role(r#"{"user_id":"alice","user_role":"unknown"}"#)]
#[case::invalid_models(r#"{"user_id":"alice","user_role":"team","models":[1]}"#)]
#[case::unknown_grants(r#"{"user_id":"alice","user_role":"team","teams":["blue"],"team_details":[{"team_id":"blue"}]}"#)]
#[tokio::test]
async fn invalid_login(#[case] session: &str) {
    let harness = fixture(Backend::Redis, session, (true, true)).await;
    let body = exchange(&harness.app, "poll", 400).await;
    assert!(body.starts_with(r#"{"error":"invalid_grant","error_description":"#));
    assert_eq!(
        body.contains("model grants for team blue"),
        session.contains("team_details")
    );
    harness.stores.load(ID).await.unwrap();
}

#[rstest]
#[case::socket(false, StatusCode::TOO_MANY_REQUESTS)]
#[case::forwarded(true, StatusCode::OK)]
#[tokio::test]
async fn throttles_starts(#[case] trust: bool, #[case] different_ip: StatusCode) {
    let app = application(&format!(
        "enable_claude_code_gateway: true\n  use_x_forwarded_for: {trust}"
    ))
    .await;
    let starts = join_all(repeat_with(|| send(&app, DEVICE, "", 200)).take(30)).await;
    assert_eq!(starts.len(), 30);
    assert_eq!(
        send(&app, DEVICE, "", 429).await,
        r#"{"detail":"Too many CLI login attempts. Try again later."}"#
    );
    let forwarded = Request::post(DEVICE)
        .header("x-forwarded-for", "192.0.2.1")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(forwarded).await.unwrap().status(), different_ip);
}

#[tokio::test]
async fn stores_only_digests() {
    let harness = fixture(Backend::Redis, SESSION, (true, true)).await;
    let device: DeviceResponse =
        serde_json::from_str(&send(&harness.app, DEVICE, "", 200).await).unwrap();
    let (id, secret) = device.device_code.expose_secret().split_once('.').unwrap();
    let flow = harness.stores.load(id).await.unwrap();
    let code = device.user_code.expose_secret().replace('-', "");
    assert_eq!(flow.poll_secret_hash, hash_token(secret));
    assert_eq!(flow.user_code_hash, Some(hash_token(&code)));
    assert!(flow.session_data.is_none());
    assert!(!flow.sso_complete);
    assert!(!flow.user_code_verified);
}

#[tokio::test]
async fn mint_error_preserves_code() {
    let harness = fixture(Backend::Local, SESSION, (true, true)).await;
    let no_key = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {enable_claude_code_gateway: true}")
    .unwrap();
    let app = mount(Arc::new(Gateway::new(
        &no_key,
        GatewayDependencies {
            urls: Arc::new(|| Ok::<CustomUrls, ConfigError>(CustomUrls::default())),
            public: None,
            stores: harness.stores.clone(),
            entropy: SharedEntropy::default(),
        },
        Arc::new(|| DateTime::UNIX_EPOCH),
    )));
    exchange(&app, "poll", 500).await;
    exchange(&harness.app, "poll", 200).await;
}

struct FailingEntropy;

impl VerifierEntropy for FailingEntropy {
    fn fill(&self, _bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        Err(getrandom::Error::UNSUPPORTED)
    }
}

#[tokio::test]
async fn failing_entropy_preserves_flow() {
    let entropy = SharedEntropy(Arc::new(FailingEntropy));
    let harness = fixture_with_entropy(Backend::Redis, SESSION, (true, true), entropy).await;
    assert_eq!(
        exchange(&harness.app, "poll", 500).await,
        r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
    harness.stores.load(ID).await.unwrap();
}

#[test]
fn load_error_keeps_source() {
    let error = GatewayError::Load(LoginError::Unavailable);
    assert!(error.source().is_some());
}

#[tokio::test]
async fn local_exchange_uses_first_team() {
    let harness = fixture(Backend::Local, SESSION, (true, true)).await;
    let body = exchange(&harness.app, "poll", 200).await;
    let access: TokenResponse = serde_json::from_str(&body).unwrap();
    let claims = decode_session_token(
        &harness.state.codec.cipher,
        access.access_token.expose_secret().as_bytes(),
    )
    .unwrap();
    assert_authority(&claims, true);
    assert!(matches!(
        harness.stores.load(ID).await,
        Err(LoginError::Expired)
    ));
    assert_eq!(exchange(&harness.app, "poll", 400).await, EXPIRED);
}

#[tokio::test]
async fn local_claim_failure_keeps_flow() {
    let harness = fixture(Backend::Local, SESSION, (true, true)).await;
    let store = harness.stores.local.as_deref().unwrap();
    let key = format!("cli_sso_session:flow:{ID}:claimed");
    assert_eq!(store.increment(&key, 600).await.unwrap(), 1_u32);
    assert_eq!(exchange(&harness.app, "poll", 400).await, EXPIRED);
    harness.stores.load(ID).await.unwrap();
}

#[tokio::test]
async fn local_malformed_session_reports_invalid_grant() {
    let session = r#"{"user_id":"alice","user_role":"unknown"}"#;
    let harness = fixture(Backend::Local, session, (true, true)).await;
    assert_eq!(
        exchange(&harness.app, "poll", 400).await,
        r#"{"error":"invalid_grant","error_description":"The login session is malformed; sign in again"}"#
    );
    harness.stores.load(ID).await.unwrap();
}

#[tokio::test]
async fn rejects_large_form() {
    let app = application("enable_claude_code_gateway: true").await;
    let body = send(
        &app,
        TOKEN,
        &"x".repeat(0x0010_0001),
        StatusCode::BAD_REQUEST.as_u16(),
    )
    .await;
    assert_eq!(body, r#"{"detail":"There was an error parsing the body"}"#);
}

#[tokio::test]
async fn mixed_case_form_media_type_decodes() {
    let app = application("enable_claude_code_gateway: true").await;
    let request = form_request(
        "POST",
        TOKEN,
        "Application/X-WWW-Form-Urlencoded; charset=UTF-8",
        "grant_type=refresh_token",
    );
    assert_eq!(
        send_response(&app, request, 401).await,
        r#"{"error":"invalid_grant","error_description":"This gateway does not issue refresh tokens; sign in again"}"#
    );
}

#[tokio::test]
async fn leading_ampersands_count_as_form_fields() {
    let app = application("enable_claude_code_gateway: true").await;
    let accepted = format!("{}grant_type=refresh_token", "&".repeat(999));
    assert_eq!(
        send(&app, TOKEN, &accepted, 401).await,
        r#"{"error":"invalid_grant","error_description":"This gateway does not issue refresh tokens; sign in again"}"#
    );
    let rejected = format!("{}grant_type=refresh_token", "&".repeat(1000));
    assert_eq!(
        send(&app, TOKEN, &rejected, 400).await,
        r#"{"detail":"Too many fields. Maximum number of fields is 1000."}"#
    );
}

#[tokio::test]
async fn multipart_uses_last_value() {
    let app = application("enable_claude_code_gateway: true").await;
    let form = concat!(
        "--field\r\nContent-Disposition: form-data; name=\"grant_type\"\r\n\r\n",
        "urn:ietf:params:oauth:grant-type:device_code\r\n",
        "--field\r\nContent-Disposition: form-data; name=\"device_code\"\r\n\r\nold\r\n",
        "--field\r\nContent-Disposition: form-data; name=\"device_code\"; filename=\"input.txt\"\r\n\r\nfile\r\n",
        "--field--\r\n",
    );
    let request = Request::post(TOKEN)
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=field")
        .body(Body::from(form))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        bytes.as_ref(),
        br#"{"error":"invalid_request","error_description":"device_code is required"}"#
    );
}

#![cfg(test)]

pub(crate) mod ports;
pub(crate) mod providers;

use self::ports::{Database, database};
use self::providers::{Ports, endpoint, provider, providers};
use super::error::CallbackError;
use super::{Dashboard as _, Services, cli::Completion, routes};
use crate::cli_login_flow::{Login, cache::Local, decode_cli_flow};
use crate::password_login::error::{LoginError, rejection};
use crate::python_hooks::PythonHooks;
use crate::sso_browser_session::custom::{CustomSso, user_defined_values};
use crate::sso_browser_session::policy::ProviderResult;
use crate::sso_browser_session::{Callback, SessionError};
use crate::sso_identity_bridge::microsoft_subject::microsoft_interactive_subject;
use crate::sso_return_targets::SsoReturnTargetError;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::agent_identity::error::AgentIdentityError;
use betterlite_auth::sso_types::identity::{
    LoginMethod, ParsedOpenIdResult, ReturnedUiTokenObject,
};
use betterlite_config::cli_attribution::cli_claim_map;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::jwt_settings::records::{RoleMap, UserRole};
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::sso_assertion_rows::{AssertionRows as _, PostgresAssertionRows};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_http_fixture::error::FixtureError;
use betterlite_models::decisions::Extra;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use tempfile::NamedTempFile;
use tokio::fs;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;

pub(crate) type TestServices = Services<Ports, Ports, Ports, Database>;
pub(crate) const MASTER: &str = "general_settings: {master_key: master}";
const GROUP: &str = "general_settings:
  master_key: master
  ui_access_mode:
    type: restricted_sso_group
    restricted_sso_group: staff
    sso_group_jwt_field: groups";
const OPAQUE: &str = r#"{"access_token":"opaque"}"#;

pub(crate) fn services(source: &str, env: &BTreeMap<String, String>) -> TestServices {
    let loader = ConfigLoader {
        lookup: env.clone(),
    };
    let mut config = loader.load(source).unwrap();
    let jwt = &mut config.sections.jwt_settings;
    jwt.sync.sync_user_role_and_teams = true;
    jwt.sync.jwt_litellm_role_map = Some(vec![RoleMap {
        jwt_role: "staff".to_owned(),
        litellm_role: UserRole::InternalUser,
    }]);
    jwt.rbac.roles_jwt_field = Some("roles".to_owned());
    let backend = Arc::new(providers(&config, env));
    let local = Arc::new(Local::new(Arc::new(|| 0.0_f64)).unwrap());
    let general = SettingsStore::from(Section::GeneralSettings);
    let login = Login::load(&backend.login, &config, &general, Some(&local)).unwrap();
    Services {
        cli: Completion {
            login,
            claim_map: cli_claim_map(env),
        },
        dashboard: database(&config, env),
        providers: backend,
        config: Arc::new(config),
    }
}

async fn get(service: Option<&Arc<TestServices>>, query: &str, cookies: &str) -> Response {
    let snapshot = service.map(Arc::clone);
    let router = routes(move || snapshot.clone());
    let mut builder = Request::builder()
        .uri(format!("https://app.test/sso/callback?{query}"))
        .extension(RequestRootPath("/proxy".to_owned()));
    if !cookies.is_empty() {
        builder = builder.header(header::COOKIE, cookies);
    }
    let request = builder.body(Body::empty()).unwrap();
    router.oneshot(request).await.unwrap()
}

#[derive(Deserialize)]
struct Detail {
    detail: String,
}
#[derive(Deserialize)]
struct Envelope {
    error: Failure,
}
#[derive(Deserialize)]
struct Failure {
    #[serde(rename = "type")]
    kind: String,
    param: String,
    code: String,
}

async fn check_detail(response: Response, status: StatusCode, expected: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert!(!response.headers().contains_key(header::LOCATION));
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Detail>(&body).unwrap().detail,
        expected
    );
}

async fn check_error(response: Response, status: StatusCode, param: &str) {
    assert_eq!(response.status(), status);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let failure = serde_json::from_slice::<Envelope>(&body).unwrap().error;
    assert_eq!(failure.kind, "auth_error");
    assert_eq!(failure.param, param);
    assert_eq!(failure.code, status.as_str());
}

#[rstest]
#[case::description(
    "error=first&error=access_denied&error_description=bad+user%2Bname&state=litellm-session-token:x",
    "OAuth error: access_denied, error_description: bad user+name"
)]
#[case::empty_description("error=blocked&error_description=", "OAuth error: blocked")]
#[case::no_description("error=0", "OAuth error: 0")]
#[tokio::test]
async fn oauth_error_first(#[case] query: &str, #[case] expected: &str) {
    let response = get(None, query, "").await;
    check_detail(response, StatusCode::UNAUTHORIZED, expected).await;
}

#[rstest]
#[case::empty_error("error=old&error=&error_description=ignored")]
#[case::missing_error("state=litellm-session-token:")]
#[tokio::test]
async fn database_before_key(#[case] query: &str) {
    check_detail(
        get(None, query, "").await,
        StatusCode::INTERNAL_SERVER_ERROR,
        CommonProxyErrors::DbNotConnectedError.as_str(),
    )
    .await;
}

#[tokio::test]
async fn key_before_provider() {
    let service = Arc::new(services("general_settings: {}", &BTreeMap::new()));
    check_error(
        get(Some(&service), "", "").await,
        StatusCode::INTERNAL_SERVER_ERROR,
        "master_key",
    )
    .await;
}

#[tokio::test]
async fn no_provider_before_cli() {
    let service = Arc::new(services(MASTER, &BTreeMap::new()));
    let response = get(Some(&service), "state=litellm-session-token:x", "").await;
    check_detail(
        response,
        StatusCode::UNAUTHORIZED,
        "Result not returned by SSO provider.",
    )
    .await;
    assert!(service.dashboard.events.lock().unwrap().is_empty());
}

#[rstest]
#[case::google("GOOGLE", "GOOGLE_CLIENT_SECRET")]
#[case::microsoft("MICROSOFT", "MICROSOFT_CLIENT_SECRET")]
#[case::generic("GENERIC", "GENERIC_CLIENT_SECRET")]
#[tokio::test]
async fn empty_id_selects_provider(#[case] prefix: &str, #[case] expected: &str) {
    let mut env = BTreeMap::from([("GENERIC_CLIENT_ID".to_owned(), "fallback".to_owned())]);
    if prefix == "GOOGLE" {
        env.insert("MICROSOFT_CLIENT_ID".to_owned(), "other".to_owned());
    }
    env.insert(format!("{prefix}_CLIENT_ID"), String::new());
    let service = Arc::new(services(MASTER, &env));
    check_error(
        get(Some(&service), "code=x", "").await,
        StatusCode::INTERNAL_SERVER_ERROR,
        expected,
    )
    .await;
    assert!(service.dashboard.events.lock().unwrap().is_empty());
}

pub(crate) fn check_session(response: &Response, location: &str, role: &str) {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], location);
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.ends_with("; Path=/; SameSite=lax; Secure"));
    let jwt = cookie
        .strip_prefix("token=")
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let mut rules = Validation::new(Algorithm::HS256);
    rules.validate_exp = false;
    let claims = decode::<ReturnedUiTokenObject>(jwt, &DecodingKey::from_secret(b"master"), &rules)
        .unwrap()
        .claims;
    assert_eq!(claims.user_id, "local");
    assert_eq!(claims.user_role, role);
    assert_eq!(claims.user_email.as_deref(), Some("user@example.org"));
    assert_eq!(claims.login_method, LoginMethod::Sso);
    assert_eq!(claims.key.expose_secret(), "session-key");
}

#[tokio::test]
async fn google_wins_with_ui_disabled() {
    let mut idp = provider("GOOGLE", OPAQUE);
    let discovery = endpoint(&format!(
        r#"{{"authorization_endpoint":"https://idp.test/authorize","token_endpoint":"http://{}/token","userinfo_endpoint":"http://{}/profile"}}"#,
        idp.token.address, idp.profile.address
    ));
    idp.env
        .insert("GOOGLE_CLIENT_ID".to_owned(), "first".to_owned());
    idp.env
        .insert("MICROSOFT_CLIENT_ID".to_owned(), "second".to_owned());
    idp.env.insert(
        "TEST_DISCOVERY".to_owned(),
        format!("http://{}", discovery.address),
    );
    idp.env.insert(
        "PROXY_BASE_URL".to_owned(),
        "https://public.test".to_owned(),
    );
    idp.env.insert(
        "GENERIC_USER_ROLE_ATTRIBUTE".to_owned(),
        "first_name".to_owned(),
    );
    let service = Arc::new(services(MASTER, &idp.env));
    assert!(service.providers.login.settings.disable_admin_ui);
    let query = "code=one%2Btwo&state=litellm-session-token";
    let response = get(Some(&service), query, "sso_state=litellm-session-token").await;
    check_session(
        &response,
        "https://public.test/proxy/ui/?login=success",
        "internal_user",
    );
    discovery.finish().unwrap();
    idp.profile.finish().unwrap();
    let token = idp.token.finish().unwrap();
    assert!(token.body.contains("client_id=first&code=one%2Btwo&redirect_uri=https%3A%2F%2Fpublic.test%2Fproxy%2Fsso%2Fcallback"));
    assert_eq!(
        *service.dashboard.events.lock().unwrap(),
        ["google", "profile", "litellm-dashboard"]
    );
}

#[tokio::test]
async fn microsoft_before_generic() {
    let mut idp = provider("MICROSOFT", OPAQUE);
    let graph = endpoint(r#"{"value":[{"id":"staff"}]}"#);
    idp.env
        .insert("MICROSOFT_CLIENT_ID".to_owned(), "middle".to_owned());
    idp.env.insert(
        "MICROSOFT_GRAPH_ENDPOINT".to_owned(),
        format!("http://{}", graph.address),
    );
    let service = Arc::new(services(GROUP, &idp.env));
    let response = get(Some(&service), "code=ms", "").await;
    check_session(
        &response,
        "https://app.test/proxy/ui/?login=success",
        "internal_user_viewer",
    );
    assert!(graph.finish().unwrap().line.contains("/me/memberOf"));
    assert!(
        idp.token
            .finish()
            .unwrap()
            .body
            .contains("client_id=middle")
    );
    idp.profile.finish().unwrap();
    assert_eq!(
        *service.dashboard.events.lock().unwrap(),
        ["ms", "profile", "staff", "litellm-dashboard"]
    );
}

#[rstest]
#[case::empty_suffix("litellm-session-token:")]
#[case::encoded("litellm-session-token%3Aid%3Acode")]
#[tokio::test]
async fn cli_only_after_exchange(#[case] state: &str) {
    let idp = provider("GENERIC", OPAQUE);
    let service = Arc::new(services(GROUP, &idp.env));
    let query = format!("code=x&state=browser&state={state}");
    let response = get(Some(&service), &query, "litellm_cp_return_to=/go").await;
    check_detail(
        response,
        StatusCode::BAD_REQUEST,
        "Invalid CLI login session id",
    )
    .await;
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
    assert!(service.dashboard.events.lock().unwrap().is_empty());
}

#[rstest]
#[case::ordinary(
    "false",
    "sso_state=wrong; litellm_oauth_state=bound",
    StatusCode::UNAUTHORIZED
)]
#[case::pkce(
    "true",
    "sso_state=bound; litellm_oauth_state=wrong",
    StatusCode::BAD_REQUEST
)]
#[tokio::test]
async fn state_cookie_guard(#[case] pkce: &str, #[case] cookies: &str, #[case] status: StatusCode) {
    let mut idp = provider("GENERIC", OPAQUE);
    idp.env
        .insert("GENERIC_CLIENT_USE_PKCE".to_owned(), pkce.to_owned());
    let service = Arc::new(services(GROUP, &idp.env));
    let response = get(Some(&service), "state=bound&code=abc", cookies).await;
    check_error(response, status, "state").await;
    assert!(matches!(idp.profile.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(idp.token.finish(), Err(FixtureError::NoRequest)));
    assert!(service.dashboard.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn group_denial_before_writes() {
    let idp = provider("GENERIC", OPAQUE);
    let service = Arc::new(services(&GROUP.replace("staff", "other"), &idp.env));
    let response = get(Some(&service), "code=abc", "").await;
    check_error(response, StatusCode::FORBIDDEN, "restricted_sso_group").await;
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
    assert!(service.dashboard.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn userinfo_and_group_claims() {
    let idp = provider("GENERIC", OPAQUE);
    let service = Arc::new(services(GROUP, &idp.env));
    let cookie = r#"sso_state=bad; sso_state="a\054b"; litellm_cp_return_to=/bad; litellm_cp_return_to="/next?q=a\054b%20c"; token=/unrelated"#;
    let response = get(
        Some(&service),
        "code=x&state=litellm-session-token:old&state=a%2Cb",
        cookie,
    )
    .await;
    check_session(&response, "/next?q=a,b%20c", "internal_user");
    let clear = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .nth(1)
        .unwrap();
    assert!(
        clear
            .to_str()
            .unwrap()
            .starts_with("litellm_cp_return_to=\"\";")
    );
    assert_eq!(
        *service.dashboard.events.lock().unwrap(),
        [
            "oidc",
            "profile",
            "ops",
            "staff",
            "internal_user",
            "cached",
            "litellm-dashboard"
        ]
    );
    let request = idp.token.finish().unwrap();
    assert!(request.body.contains(
        "client_id=lower&code=x&redirect_uri=https%3A%2F%2Fapp.test%2Fproxy%2Fsso%2Fcallback"
    ));
    idp.profile.finish().unwrap();
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn assertion_fixture() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["oauth"])
        .url
        .map(SecretString::from);
    let schema = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), schema)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).build().unwrap();
    (fixture, pool)
}

#[rstest]
#[case::dashboard("code=abc&error=")]
#[case::cli(CLI_QUERY)]
#[tokio::test]
async fn token_claims_and_assertion(#[case] query: &str) {
    let (fixture, pool) = assertion_fixture().await;
    let idp = provider(
        "GENERIC",
        r#"{"access_token":"eyJhbGciOiJub25lIn0.eyJyb2xlcyI6WyJvdGhlciJdfQ.","id_token":"eyJhbGciOiJub25lIn0.eyJpc3MiOiJpZHAifQ."}"#,
    );
    let mut snapshot = cli_service(MASTER, &idp.env).await;
    snapshot.dashboard.assertions.rows = Some(PostgresAssertionRows {
        store: PostgresStore {
            pool: Some(pool.clone()),
        },
    });
    let service = Arc::new(snapshot);
    let response = get(Some(&service), query, "").await;
    let rows = service.dashboard.assertions.rows.as_ref().unwrap();
    let retained = rows.find("local").await.unwrap();
    pool.close();
    fixture.close_async().await.unwrap();
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
    assert!(retained.is_some());
    if query == CLI_QUERY {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            *service.dashboard.events.lock().unwrap(),
            ["oidc", "profile", "ops"]
        );
        return;
    }
    check_session(
        &response,
        "https://app.test/proxy/ui/?login=success",
        "internal_user_viewer",
    );
    assert_eq!(
        *service.dashboard.events.lock().unwrap(),
        ["oidc", "profile", "ops", "litellm-dashboard"]
    );
}

#[rstest]
#[case::head("HEAD")]
#[case::post("POST")]
#[tokio::test]
async fn only_get_can_sign_in(#[case] method: &str) {
    let router = routes(|| -> Option<Arc<TestServices>> { panic!("unexpected exchange") });
    let request = Request::builder()
        .method(method)
        .uri("/sso/callback?code=x")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[header::ALLOW], "GET");
}

#[tokio::test]
async fn trailing_slash_is_unmatched() {
    let router = routes(|| -> Option<Arc<TestServices>> { panic!("unexpected exchange") });
    let request = Request::get("/sso/callback/").body(Body::empty()).unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!response.headers().contains_key(header::LOCATION));
}

#[tokio::test]
async fn safe_callback_logs() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.reopen().unwrap())
        .finish();
    let guard = set_default(subscriber);
    let response = get(
        None,
        "state=private-state&error=private-error&error_description=private-text",
        "",
    )
    .await;
    drop(guard);
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let output = fs::read_to_string(log.path()).await.unwrap();
    assert!(output.contains("Starting SSO callback"));
    assert!(output.contains("SSO provider returned an OAuth error"));
    assert!(!output.contains("private-"));
}

#[tokio::test]
async fn reject_foreign_return_cookie() {
    let idp = provider("GENERIC", OPAQUE);
    let source =
        "general_settings: {master_key: master, control_plane_url: 'https://control.test'}";
    let service = Arc::new(services(source, &idp.env));
    let response = get(
        Some(&service),
        "code=x",
        "litellm_cp_return_to=https://other.test/ui",
    )
    .await;
    check_detail(response, StatusCode::BAD_REQUEST, "Invalid return target").await;
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
}

#[tokio::test]
async fn redirect_failure_is_internal() {
    let failure = SessionError::Redirect(SsoReturnTargetError::Header(
        HeaderValue::from_bytes(b"\n").unwrap_err(),
    ));
    let response = CallbackError::Session(failure).into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!response.headers().contains_key(header::LOCATION));
}

#[rstest]
#[case::google("GOOGLE")]
#[case::microsoft("MICROSOFT")]
#[tokio::test]
async fn provider_error_before_cli(#[case] prefix: &str) {
    let mut idp = provider(prefix, OPAQUE);
    idp.env
        .insert(format!("{prefix}_CLIENT_ID"), "selected".to_owned());
    idp.env.insert(
        "TEST_DISCOVERY".to_owned(),
        format!("http://{}", idp.profile.address),
    );
    idp.env
        .insert("GENERIC_CLIENT_USE_PKCE".to_owned(), "true".to_owned());
    let service = Arc::new(services(MASTER, &idp.env));
    let response = get(
        Some(&service),
        "state=litellm-session-token:login&code=auth",
        "sso_state=other; litellm_oauth_state=litellm-session-token:login",
    )
    .await;
    check_error(response, StatusCode::UNAUTHORIZED, "state").await;
    assert!(matches!(idp.profile.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(idp.token.finish(), Err(FixtureError::NoRequest)));
    assert!(service.dashboard.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dashboard_key_refusal() {
    let error = LoginError::from(rejection(403, "key", "denied"));
    let failure = SessionError::Credential(Box::new(error));
    check_error(
        CallbackError::Session(failure).into_response(),
        StatusCode::FORBIDDEN,
        "key",
    )
    .await;
}

#[tokio::test]
async fn enrollment_failure_status() {
    let failure = SessionError::Enrollment(AgentIdentityError {
        status: 503,
        message: "unavailable".to_owned(),
    });
    check_detail(
        CallbackError::Session(failure).into_response(),
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
    )
    .await;
}

const CLI_ID: &str = "cli-SSOLogin1234";
const CLI_QUERY: &str = "state=litellm-session-token:cli-SSOLogin1234&code=ok";

async fn cli_service(source: &str, env: &BTreeMap<String, String>) -> TestServices {
    let mut service = services(source, env);
    service.dashboard.assertions.rows = Some(PostgresAssertionRows {
        store: PostgresStore { pool: None },
    });
    let record =
        decode_cli_flow(br#"{"poll_secret_hash":"cached","user_code_hash":"verify"}"#).unwrap();
    service
        .cli
        .login
        .stores
        .save(CLI_ID, &record)
        .await
        .unwrap();
    service
}

#[tokio::test]
async fn cli_restricted_group_denial() {
    let idp = provider("GENERIC", OPAQUE);
    let service = Arc::new(cli_service(&GROUP.replace("staff", "other"), &idp.env).await);
    check_error(
        get(Some(&service), CLI_QUERY, "").await,
        StatusCode::FORBIDDEN,
        "restricted_sso_group",
    )
    .await;
    assert!(service.dashboard.events.lock().unwrap().is_empty());
    assert!(
        !service
            .cli
            .login
            .stores
            .load(CLI_ID)
            .await
            .unwrap()
            .sso_complete
    );
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
}

#[tokio::test]
async fn cli_preserves_claims_and_hashes() {
    let idp = provider("GENERIC", OPAQUE);
    let service = Arc::new(cli_service(GROUP, &idp.env).await);
    let response = get(Some(&service), CLI_QUERY, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = String::from_utf8(
        to_bytes(response.into_body(), 0x4000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(page.contains("Enter the verification code"));
    let record = service.cli.login.stores.load(CLI_ID).await.unwrap();
    assert!(record.sso_complete);
    assert!(!record.user_code_verified);
    assert_eq!(record.poll_secret_hash, "cached");
    assert_eq!(record.user_code_hash.as_deref(), Some("verify"));
    let hash = record.browser_complete_token_hash.unwrap();
    assert_eq!(hash.len(), 64);
    assert!(!page.contains(&hash));
    let expected = r#"{"user_id":"local","user_email":"user@example.org","user_role":"internal_user_viewer","models":[],"teams":[],"team_details":[],"attribution_metadata":{}}"#;
    assert_eq!(
        record.session_data.unwrap(),
        serde_json::from_str::<Extra>(expected).unwrap()
    );
    assert_eq!(
        *service.dashboard.events.lock().unwrap(),
        ["oidc", "profile", "ops", "staff"]
    );
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
}

#[rstest]
#[case::absent(false)]
#[case::trusted(true)]
#[tokio::test]
async fn cli_enrolls_trusted_subject(#[case] identified: bool) {
    let service = cli_service(MASTER, &BTreeMap::new()).await;
    let (browser, run) = service
        .dashboard
        .prepare(&service.config, &service.providers.login.settings.providers);
    let subject = microsoft_interactive_subject(
        Some("ab101010-1010-1010-1010-101010101010"),
        Some("cd202020-2020-2020-2020-202020202020"),
        &[],
    )
    .unwrap();
    let identity =
        serde_json::from_str(r#"{"id":"ms","email":"User@example.org","team_ids":[]}"#).unwrap();
    let input = Callback {
        result: if identified {
            ProviderResult::Plain(&identity)
        } else {
            ProviderResult::Absent
        },
        generic_client_id: None,
        access_claims: None,
        received: None,
        subject: Some(&subject),
        assertion: None,
        base_url: "https://app.test",
        root_path: "",
        secure: true,
        return_to: None,
        control_plane_url: None,
        now: run.settings.clocks.reset_now,
    };
    let result = service.cli.complete(CLI_ID, &browser, &run, &input).await;
    check_subject(&service.dashboard, result, identified).await;
}

async fn check_subject(db: &Database, result: Result<Response, CallbackError>, identified: bool) {
    if !identified {
        check_detail(
            result.unwrap_err().into_response(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "The identity provider returned no result",
        )
        .await;
        assert!(db.events.lock().unwrap().is_empty());
        return;
    }
    assert_eq!(result.unwrap().status(), StatusCode::OK);
    assert_eq!(*db.events.lock().unwrap(), ["ms", "profile", "enrolled"]);
}

#[rstest]
#[case::synchronous("sync", "custom_sso must be an async function")]
#[case::async_failure("broken", "the SSO hook could not run")]
#[tokio::test]
async fn cli_hook_before_group(#[case] function: &str, #[case] detail: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    fs::write(&path, MASTER).await.unwrap();
    fs::write(
        dir.path().join("cli_hooks.py"),
        r#"def sync(identity):
    return {"user_id": identity.id}

async def broken(identity):
    raise ValueError("private claim " + identity.id)
"#,
    )
    .await
    .unwrap();
    let hooks = PythonHooks::new(Some(path));
    let mut general = SettingsStore::from(Section::GeneralSettings);
    general
        .insert(
            "custom_sso",
            JsonValue::String(format!("cli_hooks.{function}")),
        )
        .unwrap();
    let idp = provider("GENERIC", OPAQUE);
    let mut snapshot = cli_service(&GROUP.replace("staff", "other"), &idp.env).await;
    snapshot.dashboard.hook = CustomSso::load(&hooks, &general).await.unwrap();
    let service = Arc::new(snapshot);
    let response = get(Some(&service), CLI_QUERY, "").await;
    check_detail(response, StatusCode::INTERNAL_SERVER_ERROR, detail).await;
    assert!(service.dashboard.events.lock().unwrap().is_empty());
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
    hooks.shutdown().await;
}

#[tokio::test]
async fn cli_requires_database_rows() {
    let idp = provider("GENERIC", OPAQUE);
    let mut snapshot = cli_service(MASTER, &idp.env).await;
    snapshot.dashboard.assertions.rows = None;
    let service = Arc::new(snapshot);
    let response = get(Some(&service), CLI_QUERY, "").await;
    check_detail(
        response,
        StatusCode::INTERNAL_SERVER_ERROR,
        CommonProxyErrors::DbNotConnectedError.as_str(),
    )
    .await;
    assert!(service.dashboard.events.lock().unwrap().is_empty());
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
}

#[rstest]
#[case::integer("5", Decimal::from(5_u32))]
#[case::scientific("2.5e-2", Decimal::new(25, 3))]
#[case::zero("0", Decimal::ZERO)]
#[tokio::test]
async fn cli_identity_defaults(#[case] budget: &str, #[case] expected: Decimal) {
    let identity = ParsedOpenIdResult {
        user_id: Some("u".to_owned()),
        user_email: Some("u@example.org".to_owned()),
        user_role: Some("internal_user".to_owned()),
    };
    let mut service = services(MASTER, &BTreeMap::new());
    service.dashboard.sync.max_internal_user_budget = Some(budget.parse().unwrap());
    service.dashboard.sync.internal_user_budget_duration = Some("10d".to_owned());
    let (browser, _) = service
        .dashboard
        .prepare(&service.config, &service.providers.login.settings.providers);
    let values = user_defined_values(&browser, ProviderResult::Absent, &identity)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(values.user_id, "u");
    assert_eq!(values.user_email, identity.user_email);
    assert_eq!(values.user_role, identity.user_role);
    assert!(values.models.is_empty());
    assert_eq!(values.max_budget, Some(expected));
    assert_eq!(values.budget_duration.as_deref(), Some("10d"));
    let missing = ParsedOpenIdResult::default();
    assert_eq!(
        user_defined_values(&browser, ProviderResult::Absent, &missing)
            .await
            .unwrap(),
        None
    );
}

#![cfg(test)]
use std::str::from_utf8;
mod urls;
use super::{admin, state::LoginState};
use crate::budget_services::tests::support::redis_cache;
use crate::routes::tests::{empty_config, executor_and_shared, router, state_for};
use crate::state::ServerState;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::tests::shared_config;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
    response::Response,
};
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server_management::login_routes::cache::ExchangeCache as _;
use std::sync::Arc;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

#[tokio::test]
async fn admin_shares_audit_spawner() {
    let server = state_for(&shared_config());
    AuditSinkSlot::install(&server, &TaskTracker::new()).await;
    let parts = AuditSinkSlot::parts(&server);
    let login = LoginState::build(&server).unwrap();
    let effects = admin::effects(&login).unwrap();
    assert!(Arc::ptr_eq(&effects.audit_spawner, &parts.spawner));
    assert!(effects.store.is_some());
    assert!(effects.audit.is_none());
}

#[rstest::rstest]
#[case::form("/login", 500, "master_key")]
#[case::v2("/v2/login", 500, "master_key")]
#[case::v3("/v3/login", 404, "control_plane_url")]
#[case::exchange("/v3/login/exchange", 404, "control_plane_url")]
#[tokio::test]
async fn public_login_paths(#[case] path: &str, #[case] status: u16, #[case] param: &str) {
    let config = empty_config();
    let application = router(state_for(&config), Router::new(), Router::new());
    let response = application
        .clone()
        .oneshot(
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
    let bytes = to_bytes(response.into_body(), 10000).await.unwrap();
    let text = from_utf8(&bytes).unwrap();
    assert!(text.contains(param), "{path}: {text}");
}

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use clap::Parser as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[derive(Deserialize)]
struct LoginPayload {
    token: SecretString,
    redirect_url: String,
}
#[derive(Deserialize)]
struct Claims {
    key: String,
    user_role: String,
}
struct PersistedKey {
    team_id: String,
    models: Vec<String>,
    // the column is a double precision, read as its text so the test never handles money as a float
    max_budget: Option<String>,
}

#[tokio::test]
async fn password_login_routes_database() {
    let (fixture, state) = login_database("", &[], None).await;
    let application = router(state, Router::new(), Router::new());
    let claims = admin_login(application.clone()).await;
    assert_return_redirect(application).await;
    let persisted = persisted_key(&fixture, &claims.key).await;
    assert_eq!(persisted.team_id, "litellm-dashboard");
    assert!(persisted.models.is_empty());
    fixture.close_async().await.unwrap();
}

// login_utils reads litellm.max_ui_session_budget on every login, so a stored budget caps the next session key
#[tokio::test]
async fn db_override_max_ui_session_budget() {
    let (fixture, state) =
        login_database("litellm_settings:\n  max_ui_session_budget: 3\n", &[], None).await;
    let overrides = Arc::clone(&state.shared.config_sync.runtime_overrides);
    let application = router(state, Router::new(), Router::new());
    let configured = admin_login(application.clone()).await;
    let startup = persisted_key(&fixture, &configured.key).await;
    assert_eq!(startup.max_budget.as_deref(), Some("3"));
    overrides.set("max_ui_session_budget", JsonValue::from(7_i32));
    let overridden = admin_login(application).await;
    let stored = persisted_key(&fixture, &overridden.key).await;
    assert_eq!(stored.max_budget.as_deref(), Some("7"));
    fixture.close_async().await.unwrap();
}

// a server over a fixture database whose lifespan handed over the given coordination Redis, if any
async fn login_database(
    litellm_settings: &str,
    environment: &[(&str, &str)],
    usage: Option<Arc<RedisCache>>,
) -> (PostgresFixture, Arc<ServerState>) {
    let configured = Environment::parse_from(["login-routes-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(configured.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    // the literal config URL must count as configured without DATABASE_URL in the environment
    let yaml = format!(
        "general_settings:\n  master_key: master\n  database_url: '{}'\n  password_policy_check_breached_passwords: false\n  control_plane_url: https://cp.example\n{litellm_settings}",
        fixture.options.url.expose_secret()
    );
    let mut lookup = BTreeMap::from([("UI_PASSWORD".to_owned(), "password".to_owned())]);
    lookup.extend(
        environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    let config = ConfigLoader { lookup }.load(&yaml).unwrap();
    let (executor, mut memory) = executor_and_shared(&config);
    memory.redis.usage = usage;
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(memory));
    (fixture, Arc::new(state))
}

async fn admin_login(application: Router) -> Claims {
    let response = application
        .oneshot(
            Request::post("/v2/login")
                .header("host", "proxy.example")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"username":"admin","password":"password"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    session_claims(response).await
}

async fn assert_return_redirect(application: Router) {
    let resumed = application.oneshot(
        Request::post("/login")
            .header("host", "proxy.example")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", "other=ignored; litellm_cp_return_to=/ignored; litellm_cp_return_to=\"/ui/models?view=mine\"")
            .body(Body::from("username=admin&password=password")).unwrap()
    ).await.unwrap();
    assert_eq!(resumed.status(), 303);
    assert_eq!(resumed.headers()["location"], "/ui/models?view=mine");
    assert_eq!(resumed.headers().get_all("set-cookie").iter().count(), 2);
}

async fn session_claims(response: Response) -> Claims {
    let bytes = to_bytes(response.into_body(), 10000).await.unwrap();
    let payload: LoginPayload = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        payload.redirect_url,
        "http://proxy.example/ui?login=success"
    );
    let claims = jsonwebtoken::decode::<Claims>(
        payload.token.expose_secret(),
        &jsonwebtoken::DecodingKey::from_secret(b"master"),
        &jsonwebtoken::Validation::default(),
    )
    .unwrap()
    .claims;
    assert_eq!(claims.user_role, "proxy_admin");
    assert!(claims.key.starts_with("sk-"));
    claims
}

async fn persisted_key(fixture: &PostgresFixture, key: &str) -> PersistedKey {
    let hashed = hash_token(key);
    let (client, connection) =
        tokio_postgres::connect(fixture.options.url.expose_secret(), tokio_postgres::NoTls)
            .await
            .unwrap();
    let mut driver = JoinSet::new();
    driver.spawn(async move {
        connection.await.unwrap();
    });
    let row = client
        .query_one(
            "SELECT team_id, models, max_budget::text FROM \"LiteLLM_VerificationToken\" WHERE token=$1",
            &[&hashed],
        )
        .await
        .unwrap();
    let persisted = PersistedKey {
        team_id: row.get(0),
        models: row.get(1),
        max_budget: row.get(2),
    };
    drop(client);
    driver.shutdown().await;
    persisted
}

#[test]
fn session_failures_preserve_http_status() {
    use crate::key_persistence::error::KeyPersistenceError;
    use betterlite_server_management::password_login::error::LoginError;
    use betterlite_server_management::user_update::error::UserUpdateError;
    let error = super::session::session_error(KeyPersistenceError::Http {
        status: 418,
        message: "failure".to_owned(),
    });
    assert!(matches!(
        error,
        LoginError::User(UserUpdateError::Http { status: 418, .. })
    ));
    let plain = super::session::session_error(KeyPersistenceError::NoDatabase);
    assert!(matches!(plain, LoginError::User(UserUpdateError::Plain(_))));
}

#[tokio::test]
async fn enabled_v3_authenticates() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {control_plane_url: 'https://cp.example'}")
    .unwrap();
    let application = router(state_for(&config), Router::new(), Router::new());
    let response = application
        .oneshot(
            Request::post("/v3/login")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    let bytes = to_bytes(response.into_body(), 10000).await.unwrap();
    assert!(from_utf8(&bytes).unwrap().contains("master_key"));
}

#[derive(Deserialize)]
struct CodePayload {
    code: String,
    expires_in: u64,
}

// the admin's /v3/login answers a one-time code for the control plane instead of the session
async fn v3_code(application: Router) -> String {
    let response = application
        .oneshot(
            Request::post("/v3/login")
                .header("host", "proxy.example")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"username":"admin","password":"password"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let bytes = to_bytes(response.into_body(), 10000).await.unwrap();
    let payload: CodePayload = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(payload.expires_in, 60);
    payload.code
}

async fn exchange(application: Router, code: &str) -> Response {
    let body = serde_json::json!({ "code": code }).to_string();
    application
        .oneshot(
            Request::post("/v3/login/exchange")
                .header("host", "proxy.example")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

// proxy_server.py keeps the /v3/login code in redis_usage_cache, so the code lives in the coordination Redis
#[tokio::test]
async fn login_uses_the_coordination_redis() {
    let redis = RedisFixture::start().await.unwrap();
    let usage = redis_cache(&redis).await;
    let (fixture, state) = login_database("", &[], Some(Arc::clone(&usage))).await;
    let application = router(state, Router::new(), Router::new());
    let code = v3_code(application.clone()).await;
    let key = format!("login_code:{code}");
    let stored = usage.read(&key).await.unwrap().unwrap().fields().unwrap();
    assert_eq!(stored.redirect_url, "http://proxy.example/ui?login=success");
    let redeemed = exchange(application, &code).await;
    assert_eq!(redeemed.status(), 200);
    let bytes = to_bytes(redeemed.into_body(), 10000).await.unwrap();
    let payload: LoginPayload = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(payload.token.expose_secret(), stored.token.expose_secret());
    assert!(usage.read(&key).await.unwrap().is_none());
    fixture.close_async().await.unwrap();
}

// REDIS_HOST alone builds no login client: without a coordination Redis the code stays in the local cache
#[tokio::test]
async fn login_without_a_coordination_redis_stays_local() {
    let environment = [("REDIS_HOST", "127.0.0.1"), ("REDIS_PORT", "1")];
    let (fixture, state) = login_database("", &environment, None).await;
    assert!(state.shared.redis.usage.is_none());
    let application = router(state, Router::new(), Router::new());
    let code = v3_code(application.clone()).await;
    let redeemed = exchange(application.clone(), &code).await;
    assert_eq!(redeemed.status(), 200);
    session_claims(redeemed).await;
    let replayed = exchange(application, &code).await;
    assert_eq!(replayed.status(), 401);
    fixture.close_async().await.unwrap();
}

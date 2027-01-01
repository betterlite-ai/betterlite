#![cfg(test)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{CONTENT_TYPE, LOCATION};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::sso_types::identity::ReturnedUiTokenObject;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::key_user_writes::retry::{CallType, FailureEvent, FailureSink as _};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server_management::access_group_sync::cache::AccessGroupCache as _;
use betterlite_server_management::onboarding_routes;
use betterlite_server_management::onboarding_routes::Backend as _;
use betterlite_server_management::onboarding_routes::error::OnboardingError;
use betterlite_server_management::password_login::error::LoginError;
use betterlite_server_management::password_login::ports::SessionRequest;
use betterlite_server_management::router_weight_references::error::RouterWeightError;
use betterlite_server_management::ui_sessions::ports::SessionEviction as _;
use betterlite_server_management::user_bulk_create::key::KeyOperation;
use betterlite_server_management::user_update::error::{UpdateDetail, UserUpdateError};
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use jsonwebtoken::{DecodingKey, Validation, decode};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tempfile::{NamedTempFile, tempdir};
use tokio::fs;
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;

use super::database::mint_error;
use super::{assets, breach_checker, onboarding};
use crate::app::management::mount_public;
use crate::key_persistence::error::KeyPersistenceError;
use crate::routes::tests::{auth_state, empty_config, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;

const MASTER: &str = "general_settings: {master_key: sk-master}";
const GET: &str = "/onboarding/get_token?invite_link=invite";
const CLAIM: &str = "/onboarding/claim_token";
const BODY: &str = r#"{"invitation_link":"invite","user_id":"alice","password":"PassWord!123456"}"#;
const LOGO: &str = "https://cdn.example.org/logo.png";
const DARK: &str = "https://cdn.example.org/dark.png";
const ICON: &str = "https://cdn.example.org/icon.ico";

fn server(
    yaml: &str,
    environment: &[(&str, &str)],
    database: Option<Arc<PostgresStore>>,
) -> Arc<ServerState> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(yaml)
    .unwrap();
    let executor = chat_executor(&config, &lookup, StdRng::seed_from_u64(7)).unwrap();
    let mut values = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        lookup,
    )
    .unwrap();
    values.db = database;
    // The usual fixture clones one tracker into both clients, hiding a mix-up at the mount.
    values.http.tracker = TaskTracker::new();
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(values),
    ))
}

#[rstest]
#[case::default_enabled("{}", true)]
#[case::enabled(
    "general_settings: {password_policy_check_breached_passwords: true}",
    true
)]
#[case::disabled(
    "general_settings: {password_policy_check_breached_passwords: false}",
    false
)]
#[tokio::test]
async fn shared_breach_checker(#[case] yaml: &str, #[case] enabled: bool) {
    let state = server(yaml, &[], None);
    let checker = breach_checker(&state.config, &state.shared);
    assert_eq!(checker.enabled, enabled);
    assert_eq!(checker.base, "https://api.pwnedpasswords.com/range");
    assert_eq!(checker.timeout, Duration::from_secs(5));
    let mounted = onboarding(&state);
    assert_eq!(mounted.breach.enabled, enabled);
    assert!(Arc::ptr_eq(
        &checker.client.policy,
        &state.shared.http.policy
    ));
    assert!(TaskTracker::ptr_eq(
        &checker.client.tracker,
        &state.shared.http.tracker
    ));
    assert!(TaskTracker::ptr_eq(
        &mounted.breach.client.tracker,
        &checker.client.tracker
    ));
    if !enabled {
        assert!(
            !mounted
                .breach
                .is_breached(&SecretString::from("password"))
                .await
        );
    }
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 0x8000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn missing_master_precedes_db() {
    let state = state_for(&empty_config());
    let mounted = onboarding(&state);
    assert!(mounted.master_key.is_none());
    assert!(mounted.database.is_none());
    assert_eq!(
        mounted.sections.password_login.auth_header.as_deref(),
        Some("Authorization")
    );
    assert!(mounted.urls.proxy_base_url.is_none());
    let response = mount_public(Router::new(), &state)
        .oneshot(get(GET))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = text(response).await;
    assert!(body.contains(r#""type":"auth_error""#));
    assert!(body.contains(r#""param":"master_key""#));
    assert!(body.contains(r#""code":"500""#));
}

#[rstest]
#[case::get_token(get(GET))]
#[case::claim_token(Request::post(CLAIM).header(CONTENT_TYPE, "application/json").body(Body::from(BODY)).unwrap())]
#[tokio::test]
async fn public_without_database(#[case] request: Request<Body>) {
    let state = server(MASTER, &[], None);
    let response = mount_public(Router::new(), &state)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let expected = CommonProxyErrors::DbNotConnectedError.as_str();
    assert_eq!(
        text(response).await,
        format!(r#"{{"detail":{{"error":"{expected}"}}}}"#)
    );
}

#[rstest]
#[case::https(LOGO, LOGO)]
#[case::local("/private/logo.png", "")]
#[case::empty("", "")]
#[tokio::test]
async fn public_logo(#[case] source: &str, #[case] expected: &str) {
    let state = server(MASTER, &[("UI_LOGO_PATH", source)], None);
    let response = mount_public(Router::new(), &state)
        .oneshot(get("/get_logo_url"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        text(response).await,
        format!(r#"{{"logo_url":"{expected}"}}"#)
    );
}

#[rstest]
#[case::image("/get_image", LOGO)]
#[case::dark("/get_image?theme=dark", DARK)]
#[case::favicon("/get_favicon", ICON)]
#[tokio::test]
async fn public_redirects(#[case] path: &str, #[case] location: &str) {
    let state = server(
        MASTER,
        &[
            ("UI_LOGO_PATH", LOGO),
            ("UI_LOGO_PATH_DARK", DARK),
            ("LITELLM_FAVICON_URL", ICON),
        ],
        None,
    );
    let response = mount_public(Router::new(), &state)
        .oneshot(get(path))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(response.headers().get(LOCATION).unwrap(), location);
}

#[rstest]
#[case::packaged(&[], None, false)]
#[case::non_root(&[("LITELLM_NON_ROOT", "true")], Some("/var/lib/litellm/assets"), true)]
#[case::custom(&[("LITELLM_NON_ROOT", "true"), ("LITELLM_ASSETS_PATH", "/images"), ("LITELLM_UI_PATH", "/dashboard")], Some("/images"), true)]
#[tokio::test]
async fn packaged_paths(
    #[case] inputs: &[(&str, &str)],
    #[case] directory: Option<&str>,
    #[case] non_root: bool,
) {
    let mut env = inputs.to_vec();
    env.push(("HOME", "/home/alice"));
    let state = server(MASTER, &env, None);
    let package = tempdir().unwrap();
    let root = package.path();
    let ui = root.join("ui");
    fs::create_dir(&ui).await.unwrap();
    fs::write(ui.join("favicon.ico"), b"icon").await.unwrap();
    let files = assets(&state, &root.join("betterlite"));
    assert_eq!(files.home.as_deref(), Some(Path::new("/home/alice")));
    assert_eq!(files.bundled, root);
    assert_eq!(files.dashboard, ui);
    assert_eq!(
        files.directory.as_deref(),
        Some(directory.map_or(root, Path::new))
    );
    assert_eq!(files.non_root, non_root);
    let response = onboarding_routes::routes(onboarding(&state), files)
        .oneshot(get("/get_favicon"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CONTENT_TYPE).unwrap(),
        "image/x-icon"
    );
    assert_eq!(text(response).await, "icon");
}

#[tokio::test]
async fn broken_store_is_not_absent() {
    let store = PostgresStore { pool: None };
    let state = server(MASTER, &[], Some(Arc::new(store)));
    let database = onboarding(&state).database.unwrap();
    assert!(matches!(
        database.invitation("invite").await,
        Err(OnboardingError::Database(_))
    ));
}

#[tokio::test]
async fn session_key_fields() {
    let (fixture, store) = provision().await;
    let state = server(MASTER, &[], Some(Arc::clone(&store)));
    let database = onboarding(&state).database.unwrap();
    let request = SessionRequest {
        request_type: KeyOperation::Key,
        llm_router: None,
        models: vec!["model".to_owned()],
        aliases: BTreeMap::new(),
        config: BTreeMap::new(),
        user_id: "bob".to_owned(),
        user_role: Some("internal_user".to_owned()),
        duration: "12h".to_owned(),
        key_max_budget: Some(Decimal::from(7_i32)),
        team_id: "litellm-dashboard",
        spend: Decimal::ONE,
        metadata: None,
        allowed_routes: None,
    };
    let key = database.mint(&request).await.unwrap();
    verify_minted_fields(&store, &key).await;
    store.pool.as_ref().unwrap().close();
    fixture.close_async().await.unwrap();
}

async fn verify_minted_fields(store: &PostgresStore, key: &SecretString) {
    let client = store.session().await.unwrap();
    let row = client
        .query_one(
            r#"SELECT k.user_id, u.user_role, k.team_id, k.models,
                      k.spend = 1 AS spent, k.max_budget = 7 AS budget,
                      k.aliases #>> '{}' AS aliases, k.config #>> '{}' AS config,
                      k.expires BETWEEN now() + interval '719 minutes'
                                    AND now() + interval '721 minutes' AS duration
               FROM "LiteLLM_VerificationToken" k
               JOIN "LiteLLM_UserTable" u ON u.user_id = k.user_id
               WHERE k.token = $1"#,
            &[&hash_token(key.expose_secret())],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>("user_id"), "bob");
    assert_eq!(row.get::<_, String>("user_role"), "internal_user");
    assert_eq!(row.get::<_, String>("team_id"), "litellm-dashboard");
    assert_eq!(row.get::<_, Vec<String>>("models"), ["model"]);
    assert_eq!(row.get::<_, String>("aliases"), "{}");
    assert_eq!(row.get::<_, String>("config"), "{}");
    assert!(row.get::<_, bool>("spent"));
    assert!(row.get::<_, bool>("budget"));
    assert!(row.get::<_, bool>("duration"));
}

#[tokio::test]
async fn evicts_late_key_cache() {
    let mut config = empty_config();
    config.sections.database_urls.config_url =
        Some(SecretString::from("postgresql://localhost:1/test"));
    let state = auth_state(&config);
    let database = onboarding(&state).database.unwrap();
    let _installed = Slot::install(&state).await.unwrap();
    let composed = Slot::composed(&state.auth_key_lookup).unwrap();
    composed
        .cache
        .set(Some("previous"), &"old", WriteOptions::default())
        .unwrap();
    assert!(composed.cache.get("previous", true).is_some());
    database.evict(&["previous".to_owned()]).await.unwrap();
    assert!(composed.cache.get("previous", true).is_none());
    let cache = &state.shared.auth_cache;
    let group = "access_group_id:group";
    cache
        .set(Some(group), &"model", WriteOptions::default())
        .unwrap();
    assert!(cache.get(group, true).is_some());
    database.delete_access_group("group").await.unwrap();
    assert!(cache.get(group, true).is_none());
}

#[test]
fn mint_errors_keep_http_detail() {
    let error = mint_error(KeyPersistenceError::Http {
        status: 409,
        message: "already exists".to_owned(),
    });
    assert!(matches!(error, LoginError::User(UserUpdateError::Http {
        status: 409,
        detail: UpdateDetail::Error(message),
    }) if message == "already exists"));
    let weights = KeyPersistenceError::RouterWeights(RouterWeightError::DatabaseUnavailable);
    assert!(matches!(
        mint_error(weights),
        LoginError::User(UserUpdateError::Http {
            status: 503,
            detail: UpdateDetail::Text(_),
        })
    ));
    assert!(matches!(
        mint_error(KeyPersistenceError::NoDatabase),
        LoginError::Store(_)
    ));
}

#[tokio::test]
async fn logs_write_without_secrets() {
    let state = server(MASTER, &[], Some(Arc::new(PostgresStore { pool: None })));
    let database = onboarding(&state).database.unwrap();
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let _guard = set_default(subscriber);
    database
        .record(FailureEvent {
            call_type: CallType::InsertData,
            error: &KeyUserWriteError::MissingField { field: "user_id" },
            traceback: "private details".to_owned(),
            duration: Duration::ZERO,
        })
        .await;
    let message = fs::read_to_string(log.path()).await.unwrap();
    assert!(message.contains("onboarding session write failed"));
    assert!(message.contains("insert_data"));
    assert!(!message.contains("private details"));
}

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const SEED: &str = r#"
INSERT INTO "LiteLLM_UserTable" (user_id,user_role,user_email,models)
VALUES ('admin','proxy_admin','admin@example.org','{}'),
       ('alice','internal_user','alice@example.org','{}');
INSERT INTO "LiteLLM_InvitationLink" (id,user_id,created_at,expires_at,created_by,updated_at,updated_by)
VALUES ('invite','alice',now(),now()+interval '1 day','admin',now(),'admin');
INSERT INTO "LiteLLM_VerificationToken" (token,user_id,team_id,models)
VALUES ('previous','alice','litellm-dashboard','{}');
"#;

async fn provision() -> (PostgresFixture, Arc<PostgresStore>) {
    let configured = Environment::parse_from(["onboarding"])
        .url
        .map(SecretString::from);
    let mut statements = pinned_schema::statements().await.unwrap();
    statements.push(SEED.to_owned());
    let fixture = PostgresFixture::provision_with_statements(configured.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let connection = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(connection, NoTls))
        .build()
        .unwrap();
    (fixture, Arc::new(PostgresStore { pool: Some(pool) }))
}

#[derive(Deserialize)]
struct Login {
    login_url: String,
    token: SecretString,
}

async fn ui_key(response: Response, prefix: &str) -> SecretString {
    assert_eq!(response.status(), StatusCode::OK);
    let login: Login = serde_json::from_str(&text(response).await).unwrap();
    assert!(login.login_url.starts_with(prefix));
    let mut validation = Validation::default();
    validation.required_spec_claims.clear();
    let token = decode::<ReturnedUiTokenObject>(
        login.token.expose_secret(),
        &DecodingKey::from_secret(b"sk-master"),
        &validation,
    )
    .unwrap()
    .claims;
    assert_eq!(token.auth_header_name, "X-Invite");
    assert_eq!(token.server_root_path, "/proxy");
    assert_eq!(token.user_id, "alice");
    token.key
}

async fn verify_sessions(store: &PostgresStore, key: &SecretString) {
    let client = store.session().await.unwrap();
    let fresh = client.query_one(
        r#"SELECT token, user_id, team_id, max_budget = 7 AS budget,
           expires BETWEEN now() + interval '89 minutes' AND now() + interval '91 minutes' AS duration
           FROM "LiteLLM_VerificationToken" WHERE user_id = 'alice'"#, &[]
    ).await.unwrap();
    assert_eq!(
        fresh.get::<_, String>("token"),
        hash_token(key.expose_secret())
    );
    assert_eq!(fresh.get::<_, String>("team_id"), "litellm-dashboard");
    assert!(fresh.get::<_, bool>("budget"));
    assert!(fresh.get::<_, bool>("duration"));
    let archived = client
        .query_one(
            r#"SELECT token FROM "LiteLLM_DeletedVerificationToken" WHERE user_id = 'alice'"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(archived.get::<_, String>("token"), "previous");
}

#[tokio::test]
async fn claim_replaces_session() {
    let (fixture, store) = provision().await;
    let state = server(
        "general_settings: {master_key: sk-master, password_policy_check_breached_passwords: false, litellm_key_header_name: X-Invite}\nlitellm_settings: {max_ui_session_budget: 7}",
        &[
            ("PROXY_BASE_URL", "https://public.example.org"),
            ("SERVER_ROOT_PATH", "/proxy"),
            ("LITELLM_UI_SESSION_DURATION", "90m"),
        ],
        Some(Arc::clone(&store)),
    );
    let cache = &state.shared.auth_cache;
    cache
        .set(Some("previous"), &"old", WriteOptions::default())
        .unwrap();
    assert!(cache.get("previous", true).is_some());
    let router = mount_public(Router::new(), &state);
    let invite = router.clone().oneshot(get(GET)).await.unwrap();
    let key = ui_key(
        invite,
        "https://public.example.org/proxy/ui/onboarding?token=",
    )
    .await;
    let claim = Request::post(CLAIM)
        .header(CONTENT_TYPE, "application/json")
        .header("x-invite", key.expose_secret())
        .body(Body::from(BODY))
        .unwrap();
    let result = router.oneshot(claim).await.unwrap();
    let session = ui_key(result, "https://public.example.org/proxy/ui?login=success").await;
    assert!(cache.get("previous", true).is_none());
    verify_sessions(&store, &session).await;
    drop(state);
    store.pool.as_ref().unwrap().close();
    fixture.close_async().await.unwrap();
}

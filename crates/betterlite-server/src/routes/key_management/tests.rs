#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::python_hooks::PythonHooks;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::TempDir;
use tokio_postgres::{Config as PgConfig, NoTls};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::routes;
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::shared_from_startup;
use crate::state::ServerState;
use crate::state::audit_sink::Slot as AuditSinkSlot;

const GENERATE_PATH: &str = "/key/generate";
const SERVICE_ACCOUNT_PATH: &str = "/key/service-account/generate";
const TEAM_SQL: &str =
    r#"INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles) VALUES ('team-1', '[]')"#;
const TOKEN_COUNT_SQL: &str = r#"SELECT COUNT(*) FROM "LiteLLM_VerificationToken""#;
const AUDIT_ROWS_SQL: &str = r#"SELECT "action", "object_id" FROM "LiteLLM_AuditLog""#;

const GENERATE_HOOK: &str = r#"
async def on_generate(data):
    return {"decision": False, "message": "blocked by custom_key_generate"}
"#;

const POLICY_HOOK: &str = r#"
async def on_policy(data):
    if data.get("operation") != "generate":
        return {"decision": False, "message": "unexpected operation"}
    return {"decision": False, "message": "blocked by custom_key_policy"}
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    pool: Pool,
    state: Arc<ServerState>,
    router: Router,
    tasks: TaskTracker,
    _directory: Option<TempDir>,
}

impl Database {
    async fn open(general: &str, settings: &str, hook: Option<&str>) -> Self {
        let (fixture, pool) = provision().await;
        let config = config_for(&fixture, general, settings);
        let (python, directory) = python_hooks(hook);
        let state = state_with_hooks(&config, python, &pool).await;
        let tasks = TaskTracker::new();
        let router = routes(&state)
            .layer(Extension(tasks.clone()))
            .layer(Extension(admin_context()));
        Self {
            fixture,
            pool,
            state,
            router,
            tasks,
            _directory: directory,
        }
    }

    async fn post(&self, path: &str, body: &str) -> (StatusCode, JsonData) {
        let request = Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let parsed: JsonData = serde_json::from_slice(&bytes).unwrap();
        (status, parsed)
    }

    async fn seed_team(&self) {
        let client = self.pool.get().await.unwrap();
        client.execute(TEAM_SQL, &[]).await.unwrap();
    }

    async fn token_count(&self) -> i64 {
        let client = self.pool.get().await.unwrap();
        let row = client.query_one(TOKEN_COUNT_SQL, &[]).await.unwrap();
        row.get::<_, i64>(0)
    }

    async fn audit_rows(&self) -> Vec<(String, String)> {
        let client = self.pool.get().await.unwrap();
        let rows = client.query(AUDIT_ROWS_SQL, &[]).await.unwrap();
        rows.into_iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
            .collect()
    }

    async fn drain(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    async fn close(self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

async fn provision() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["key-management-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let connection: PgConfig = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(connection, NoTls))
        .max_size(4)
        .build()
        .unwrap();
    (fixture, pool)
}

fn config_for(fixture: &PostgresFixture, general: &str, settings: &str) -> Config {
    let text = format!(
        "general_settings:\n  master_key: test-key-management-master\n  database_url: {}\n{general}{settings}",
        fixture.options.url.expose_secret()
    );
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&text)
    .unwrap()
}

fn python_hooks(source: Option<&str>) -> (Arc<PythonHooks>, Option<TempDir>) {
    let Some(hook_source) = source else {
        return (Arc::new(PythonHooks::new(None)), None);
    };
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("b10439_hooks.py"), hook_source).unwrap();
    let config_path = directory.path().join("config.yaml");
    fs::write(&config_path, b"model_list: []\n").unwrap();
    (
        Arc::new(PythonHooks::new(Some(config_path))),
        Some(directory),
    )
}

// the test database goes into the outputs, so the shared audit pipeline writes its rows there
async fn state_with_hooks(
    config: &Config,
    python: Arc<PythonHooks>,
    pool: &Pool,
) -> Arc<ServerState> {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut startup = StartupOutputs::in_memory().unwrap();
    startup.python_hooks = python;
    startup.db = Some(Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    }));
    let tasks = TaskTracker::new();
    let shared = shared_from_startup(config, &executor, startup, &tasks, false)
        .await
        .unwrap();
    Arc::new(ServerState::new(config, Arc::new(executor), shared))
}

fn admin_context() -> AuthContext {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"user_id":"admin","user_role":"proxy_admin"}"#).unwrap();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("auth constructs");
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","auth_method":"api_key"}"#,
    )
    .unwrap();
    principal.source_key = SourceKey(Some(auth));
    AuthContext { principal }
}

fn response_text<'body>(body: &'body JsonData, path: &[&str]) -> &'body str {
    let mut value = body;
    for key in path {
        let JsonData::Object(object) = value else {
            panic!("response path does not point to an object");
        };
        let Some(found) = object.get(*key) else {
            panic!("response path is missing a field");
        };
        value = found;
    }
    let JsonData::String(text) = value else {
        panic!("response path does not point to text");
    };
    text
}

fn response_token_id(body: &JsonData) -> String {
    let JsonData::Object(fields) = body else {
        panic!("generated key response is not an object");
    };
    let Some(JsonData::String(token_id)) = fields.get("token_id") else {
        panic!("generated key response has no token_id");
    };
    token_id.clone()
}

async fn assert_generation_denial(
    db: &Database,
    path: &str,
    request: &str,
    expected: &str,
    service: bool,
) {
    let (status, body) = db.post(path, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let response_path = if service {
        &["detail"][..]
    } else {
        &["error", "message"][..]
    };
    assert_eq!(response_text(&body, response_path), expected);
}

#[tokio::test]
async fn generate_runs_the_generate_hook() {
    let db = Database::open(
        "  custom_key_generate: b10439_hooks.on_generate\n",
        "",
        Some(GENERATE_HOOK),
    )
    .await;
    db.seed_team().await;
    assert_generation_denial(
        &db,
        GENERATE_PATH,
        "{}",
        "blocked by custom_key_generate",
        false,
    )
    .await;
    assert_generation_denial(
        &db,
        SERVICE_ACCOUNT_PATH,
        r#"{"team_id":"team-1"}"#,
        "blocked by custom_key_generate",
        true,
    )
    .await;
    assert_eq!(db.token_count().await, 0);
    db.close().await;
}

#[rstest::rstest]
#[case::normal(GENERATE_PATH, r#"{"key_alias":"policy-normal"}"#, false)]
#[case::service_account(
    SERVICE_ACCOUNT_PATH,
    r#"{"team_id":"team-1","key_alias":"policy-service"}"#,
    true
)]
#[tokio::test]
async fn generate_runs_the_policy_hook(
    #[case] path: &'static str,
    #[case] request: &'static str,
    #[case] service: bool,
) {
    let db = Database::open(
        "  custom_key_policy: b10439_hooks.on_policy\n",
        "",
        Some(POLICY_HOOK),
    )
    .await;
    db.seed_team().await;
    assert_generation_denial(&db, path, request, "blocked by custom_key_policy", service).await;
    assert_eq!(db.token_count().await, 0);
    db.close().await;
}

#[tokio::test]
async fn generate_answers_hook_load_failure() {
    let db = Database::open(
        "  custom_key_generate: b10439_hooks.missing\n",
        "",
        Some(GENERATE_HOOK),
    )
    .await;
    let (normal_status, normal_body) = db.post(GENERATE_PATH, "{}").await;
    assert_eq!(normal_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(response_text(&normal_body, &["error", "message"]).contains("b10439_hooks.missing"));
    let (service_status, service_body) = db
        .post(SERVICE_ACCOUNT_PATH, r#"{"team_id":"team-1"}"#)
        .await;
    assert_eq!(service_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response_text(&service_body, &["error", "message"]),
        "Internal server error"
    );
    assert_eq!(db.token_count().await, 0);
    db.close().await;
}

#[tokio::test]
async fn generate_schedules_the_generated_event() {
    let db = Database::open("", "litellm_settings:\n  store_audit_logs: true\n", None).await;
    let _parts = AuditSinkSlot::parts_with_tracker(&db.state, &db.tasks);
    let (status, body) = db
        .post(GENERATE_PATH, r#"{"key_alias":"generated-audit"}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    let generated_id = response_token_id(&body);
    db.drain().await;
    let rows = db.audit_rows().await;
    assert_eq!(rows, vec![(String::from("created"), generated_id)]);
    db.close().await;
}

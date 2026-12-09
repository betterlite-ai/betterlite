#![cfg(test)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_policy_store::deadline::TlsCanceller;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::AuthContext;
use chrono::Utc;
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use crate::tool_policy_routes::decode::{decode_override_query, decode_tool_policy};
use crate::tool_policy_routes::routes::routes;
use crate::tool_policy_routes::state::ToolPolicyState;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    registry: Arc<Mutex<ToolPolicyRegistry>>,
}

impl Harness {
    async fn start() -> Self {
        let url = Environment::parse_from(["tool-policy-route-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the catalogs are UTF-8");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a Postgres database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .expect("the fixture pool builds");
        Self {
            fixture,
            pool,
            registry: Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        }
    }

    fn state(&self) -> ToolPolicyState {
        ToolPolicyState {
            store: Some(Arc::new(PostgresStore {
                pool: Some(self.pool.clone()),
            })),
            registry: Arc::clone(&self.registry),
            canceller: Box::new(TlsCanceller { tls: NoTls }),
            deadline: Duration::from_secs(5),
            now: Utc::now,
        }
    }

    fn router(&self) -> Router {
        routes(self.state())
    }

    async fn batch(&self, sql: &str) {
        let client = self.pool.get().await.expect("a fixture connection");
        client
            .batch_execute(sql)
            .await
            .expect("the statement batch runs");
    }

    async fn insert_team(&self, team_id: &str) {
        let client = self.pool.get().await.expect("a fixture connection");
        client
            .execute(
                r#"INSERT INTO "LiteLLM_TeamTable" (team_id) VALUES ($1)"#,
                &[&team_id],
            )
            .await
            .expect("the team row inserts");
    }

    async fn insert_token(&self, token: &str) -> String {
        let hashed = hash_token(token);
        let user_id = "user-1";
        let client = self.pool.get().await.expect("a fixture connection");
        client
            .execute(
                r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id) VALUES ($1, $2)"#,
                &[&hashed, &user_id],
            )
            .await
            .expect("the token row inserts");
        hashed
    }

    async fn insert_permission(&self, permission_id: &str) {
        let blocked: Vec<String> = Vec::new();
        let client = self.pool.get().await.expect("a fixture connection");
        client
            .execute(
                r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, blocked_tools) VALUES ($1, $2)"#,
                &[&permission_id, &blocked],
            )
            .await
            .expect("the permission row inserts");
    }

    async fn permissions(&self) -> Vec<(String, Vec<String>)> {
        let client = self.pool.get().await.expect("a fixture connection");
        let rows = client
            .query(
                r#"SELECT object_permission_id, COALESCE(blocked_tools, ARRAY[]::text[]) FROM "LiteLLM_ObjectPermissionTable" ORDER BY object_permission_id"#,
                &[],
            )
            .await
            .expect("the permission rows read");
        rows.iter().map(|row| (row.get(0), row.get(1))).collect()
    }

    async fn team_permission(&self, team_id: &str) -> Option<String> {
        let client = self.pool.get().await.expect("a fixture connection");
        let row = client
            .query_opt(
                r#"SELECT object_permission_id FROM "LiteLLM_TeamTable" WHERE team_id = $1"#,
                &[&team_id],
            )
            .await
            .expect("the team row reads");
        row.and_then(|found| found.get::<_, Option<String>>(0))
    }

    async fn token_permission(&self, hashed: &str) -> Option<String> {
        let client = self.pool.get().await.expect("a fixture connection");
        let row = client
            .query_opt(
                r#"SELECT object_permission_id FROM "LiteLLM_VerificationToken" WHERE token = $1"#,
                &[&hashed],
            )
            .await
            .expect("the token row reads");
        row.and_then(|found| found.get::<_, Option<String>>(0))
    }

    async fn tool_row(&self, tool_name: &str) -> Option<(String, String, Option<String>)> {
        let client = self.pool.get().await.expect("a fixture connection");
        let row = client
            .query_opt(
                r#"SELECT input_policy, output_policy, updated_by FROM "LiteLLM_ToolTable" WHERE tool_name = $1"#,
                &[&tool_name],
            )
            .await
            .expect("the tool row reads");
        row.map(|found| (found.get(0), found.get(1), found.get(2)))
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

fn empty_state() -> ToolPolicyState {
    ToolPolicyState {
        store: None,
        registry: Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        canceller: Box::new(TlsCanceller { tls: NoTls }),
        deadline: Duration::from_secs(5),
        now: Utc::now,
    }
}

fn caller(user_id: &str) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: String::from("caller"),
            issuer: None,
            audience: Vec::new(),
            user: Some(UserIdentity {
                id: String::from(user_id),
                external_id: None,
                user_name: None,
                email: None,
                display_name: None,
            }),
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(None),
        },
    }
}

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    fn detail(&self) -> String {
        serde_json::from_slice::<DetailBody>(&self.body)
            .expect("a detail body")
            .detail
    }
}

#[derive(Deserialize)]
struct DetailBody {
    detail: String,
}

async fn send(
    router: Router,
    method: Method,
    uri: &str,
    body: Option<&str>,
    caller: Option<&AuthContext>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let mut request = builder
        .body(body.map_or_else(Body::empty, |text| Body::from(text.to_owned())))
        .expect("the request builds");
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    let response = router.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    Reply {
        status,
        body: bytes.to_vec(),
    }
}

// The insert trigger plays the competing writer: it attaches the winner row before the conditional update runs.
const RACE_TRIGGER: &str = r#"
CREATE FUNCTION b062_attach_race() RETURNS trigger AS $$
BEGIN
    UPDATE "LiteLLM_TeamTable" SET object_permission_id = 'winner'
        WHERE team_id = 'team-race' AND object_permission_id IS NULL;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER b062_attach_race BEFORE INSERT ON "LiteLLM_ObjectPermissionTable"
    FOR EACH ROW EXECUTE FUNCTION b062_attach_race();
"#;

#[tokio::test]
async fn attach_race_cleans_orphan() {
    let harness = Harness::start().await;
    harness.insert_permission("winner").await;
    harness.insert_team("team-race").await;
    harness.batch(RACE_TRIGGER).await;
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"get_weather","input_policy":"blocked","team_id":"team-race"}"#),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        harness.permissions().await,
        vec![(String::from("winner"), vec![String::from("get_weather")],)]
    );
    assert_eq!(
        harness.team_permission("team-race").await.as_deref(),
        Some("winner")
    );
    harness.close().await;
}

#[tokio::test]
async fn delete_allocates_permission() {
    let harness = Harness::start().await;
    harness.insert_team("team-empty").await;
    let reply = send(
        harness.router(),
        Method::DELETE,
        "/v1/tool/get_weather/overrides?team_id=team-empty",
        None,
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail(),
        "No override found for tool 'get_weather' with the given scope"
    );
    let permissions = harness.permissions().await;
    assert_eq!(permissions.len(), 1);
    let (permission_id, blocked) = permissions.first().expect("one permission row");
    assert!(blocked.is_empty());
    assert_eq!(
        harness.team_permission("team-empty").await.as_deref(),
        Some(permission_id.as_str())
    );
    harness.close().await;
}

#[tokio::test]
async fn key_scope_resolves_a_raw_sk_key() {
    let harness = Harness::start().await;
    let hashed = harness.insert_token("sk-raw-key").await;
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"get_weather","input_policy":"blocked","key_hash":"sk-raw-key"}"#),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let permission_id = harness
        .token_permission(&hashed)
        .await
        .expect("the token carries a permission");
    assert_eq!(
        harness.permissions().await,
        vec![(permission_id, vec![String::from("get_weather")])]
    );
    harness.close().await;
}

#[tokio::test]
async fn refresh_failure_keeps_write() {
    let harness = Harness::start().await;
    harness.registry.lock().expect("the registry").initialized = true;
    harness
        .batch(r#"DROP TABLE "LiteLLM_ObjectPermissionTable""#)
        .await;
    let context = caller("user-7");
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"get_weather","input_policy":"blocked"}"#),
        Some(&context),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let (input_policy, output_policy, updated_by) = harness
        .tool_row("get_weather")
        .await
        .expect("the policy write persists");
    assert_eq!(input_policy, "blocked");
    assert_eq!(output_policy, "untrusted");
    assert_eq!(updated_by.as_deref(), Some("user-7"));
    harness.close().await;
}

#[tokio::test]
async fn composed_paths_are_unique() {
    let router = routes(empty_state());
    let policy = send(router.clone(), Method::POST, "/v1/tool/policy", None, None).await;
    assert_eq!(policy.status, StatusCode::UNPROCESSABLE_ENTITY);
    let overrides = send(
        router.clone(),
        Method::DELETE,
        "/v1/tool/get_weather/overrides?team_id=team-a",
        None,
        None,
    )
    .await;
    assert_eq!(overrides.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        overrides.detail(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
    let report = send(router, Method::GET, "/v1/tool/get_weather", None, None).await;
    assert_eq!(report.status, StatusCode::NOT_FOUND);
    assert_eq!(report.detail(), "Not Found");
}

#[rstest]
fn replays_the_tool_policy_request_corpus(
    #[files("fuzz/corpus/tool_policy_request/*")] path: PathBuf,
) {
    let bytes = std::fs::read(path).expect("a corpus file");
    drop(decode_tool_policy(&bytes));
    drop(decode_override_query(&bytes));
}

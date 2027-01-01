#![cfg(test)]

use std::fs::read;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::auth_reconnect::serving::{ServingEngine, ServingReconnect};
use betterlite_db::auth_reconnect::settings::ReconnectSettings;
use betterlite_db::database_refresh::handle::{PoolHandle as _, PoolProvider as _, PoolTransport};
use betterlite_db::database_refresh::native::{NativePool, NativePoolProvider};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_policy_store::deadline::TlsCanceller;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::{ToolInputPolicy, ToolOutputPolicy};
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
use tokio_postgres::types::ToSql;
use tower::ServiceExt as _;

const TEAM_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_TeamTable" (team_id) VALUES ($1)"#;
const TOKEN_INSERT_SQL: &str =
    r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id) VALUES ($1, $2)"#;
const PERMISSION_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, blocked_tools) VALUES ($1, $2)"#;
const TEAM_PERMISSION_SQL: &str =
    r#"SELECT object_permission_id FROM "LiteLLM_TeamTable" WHERE team_id = $1"#;
const TOKEN_PERMISSION_SQL: &str =
    r#"SELECT object_permission_id FROM "LiteLLM_VerificationToken" WHERE token = $1"#;
const TOKEN_ATTACH_FIXTURE_SQL: &str =
    r#"UPDATE "LiteLLM_VerificationToken" SET object_permission_id = $2 WHERE token = $1"#;
const TEAM_ATTACH_FIXTURE_SQL: &str =
    r#"UPDATE "LiteLLM_TeamTable" SET object_permission_id = $2 WHERE team_id = $1"#;
const TOOL_ROW_SQL: &str = r#"SELECT input_policy, output_policy, updated_by FROM "LiteLLM_ToolTable" WHERE tool_name = $1"#;
// A rename hides the relation from the refresh and leaves the seven keys that reference it intact.
const HIDE_PERMISSION_TABLE_SQL: &str =
    r#"ALTER TABLE "LiteLLM_ObjectPermissionTable" RENAME TO "b062_hidden_object_permission""#;
const DROP_TOOL_TABLE_SQL: &str = r#"DROP TABLE "LiteLLM_ToolTable""#;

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

    fn router(&self) -> Router {
        routes(policy_state(
            Some(Arc::new(PostgresStore {
                pool: Some(self.pool.clone()),
            })),
            Arc::clone(&self.registry),
            None,
        ))
    }

    async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        self.pool
            .get()
            .await
            .expect("a fixture connection")
            .execute(sql, params)
            .await
            .expect("the statement runs");
    }

    async fn insert_token(&self, token: &str) -> String {
        let hashed = hash_token(token);
        let user_id = "user-1";
        self.execute(TOKEN_INSERT_SQL, &[&hashed, &user_id]).await;
        hashed
    }

    async fn insert_permission(&self, permission_id: &str) {
        let blocked: Vec<String> = Vec::new();
        self.execute(PERMISSION_INSERT_SQL, &[&permission_id, &blocked])
            .await;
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

    async fn scope_permission(&self, sql: &str, key: &str) -> Option<String> {
        let client = self.pool.get().await.expect("a fixture connection");
        let row = client.query_opt(sql, &[&key]).await.expect("a scope id");
        row.and_then(|found| found.get::<_, Option<String>>(0))
    }

    // the route reads the pool the reconnect probes, as the lifespan's serving pool and its one reconnect are
    fn serving(&self) -> (Arc<NativePool>, Arc<ServingReconnect>) {
        let raw = self.fixture.options.url.expose_secret();
        let separator = if raw.contains('?') { '&' } else { '?' };
        let url = SecretString::from(format!("{raw}{separator}sslmode=disable"));
        let transport = PoolTransport { max_size: Some(4) };
        let pool = Arc::new(
            NativePoolProvider
                .build(&url, Some(&transport))
                .expect("the native pool builds"),
        );
        let engine = ServingEngine {
            pool: Arc::clone(&pool),
            availability: Arc::new(Availability::default()),
            reader: None,
        };
        let reconnect = ServingReconnect::new(
            engine,
            ReconnectSettings::default(),
            Arc::new(SystemClock),
            Some(url),
        );
        (pool, Arc::new(reconnect))
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

fn policy_state(
    store: Option<Arc<PostgresStore>>,
    registry: Arc<Mutex<ToolPolicyRegistry>>,
    reconnect: Option<Arc<ServingReconnect>>,
) -> ToolPolicyState {
    ToolPolicyState {
        store: store.map(RoutedStores::writer_only),
        reconnect,
        registry,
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

    fn body_text(&self) -> String {
        String::from_utf8(self.body.clone()).expect("the response body is UTF-8 text")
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
const RACE_FUNCTION_SQL: &str = r#"
CREATE FUNCTION b062_attach_race() RETURNS trigger AS $$
BEGIN
    UPDATE "LiteLLM_TeamTable" SET object_permission_id = 'winner'
        WHERE team_id = 'team-race' AND object_permission_id IS NULL;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
"#;

const RACE_TRIGGER_SQL: &str = r#"CREATE TRIGGER b062_attach_race BEFORE INSERT ON "LiteLLM_ObjectPermissionTable" FOR EACH ROW EXECUTE FUNCTION b062_attach_race()"#;

#[tokio::test]
async fn attach_race_cleans_orphan() {
    let harness = Harness::start().await;
    harness.insert_permission("winner").await;
    harness.execute(TEAM_INSERT_SQL, &[&"team-race"]).await;
    harness.execute(RACE_FUNCTION_SQL, &[]).await;
    harness.execute(RACE_TRIGGER_SQL, &[]).await;
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"get_weather","input_policy":"blocked","team_id":"team-race"}"#),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "betterlite answered {}",
        reply.body_text()
    );
    assert_eq!(
        harness.permissions().await,
        vec![(String::from("winner"), vec![String::from("get_weather")],)]
    );
    assert_eq!(
        harness
            .scope_permission(TEAM_PERMISSION_SQL, "team-race")
            .await
            .as_deref(),
        Some("winner")
    );
    harness.close().await;
}

#[tokio::test]
async fn delete_allocates_permission() {
    let harness = Harness::start().await;
    harness.execute(TEAM_INSERT_SQL, &[&"team-empty"]).await;
    let reply = send(
        harness.router(),
        Method::DELETE,
        "/v1/tool/get_weather/overrides?team_id=team-empty",
        None,
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::NOT_FOUND,
        "betterlite answered {}",
        reply.body_text()
    );
    assert_eq!(
        reply.detail(),
        "No override found for tool 'get_weather' with the given scope"
    );
    let permissions = harness.permissions().await;
    assert_eq!(permissions.len(), 1);
    let (stored, blocked) = permissions.first().expect("one permission row");
    assert!(blocked.is_empty());
    assert_eq!(
        harness
            .scope_permission(TEAM_PERMISSION_SQL, "team-empty")
            .await
            .as_deref(),
        Some(stored.as_str())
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
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "betterlite answered {}",
        reply.body_text()
    );
    let attached = harness
        .scope_permission(TOKEN_PERMISSION_SQL, &hashed)
        .await
        .expect("the token carries a permission");
    assert_eq!(
        harness.permissions().await,
        vec![(attached, vec![String::from("get_weather")])]
    );
    harness.close().await;
}

// The insert trigger turns a needless allocation into a visible failure, so the reused permission must be found first.
const REJECT_INSERT_FUNCTION_SQL: &str = "CREATE FUNCTION b062_reject_permission_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'b062: an existing permission must be reused'; END $$";

const REJECT_INSERT_TRIGGER_SQL: &str = r#"CREATE TRIGGER b062_reject_permission_insert BEFORE INSERT ON "LiteLLM_ObjectPermissionTable" FOR EACH ROW EXECUTE FUNCTION b062_reject_permission_insert()"#;

#[tokio::test]
async fn key_reuses_existing_permission() {
    let harness = Harness::start().await;
    let hashed = harness.insert_token("sk-key").await;
    harness.insert_permission("key-permission").await;
    harness
        .execute(TOKEN_ATTACH_FIXTURE_SQL, &[&hashed, &"key-permission"])
        .await;
    harness.execute(REJECT_INSERT_FUNCTION_SQL, &[]).await;
    harness.execute(REJECT_INSERT_TRIGGER_SQL, &[]).await;
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"get_weather","input_policy":"blocked","key_hash":"sk-key"}"#),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "betterlite answered {}",
        reply.body_text()
    );
    let permissions = harness.permissions().await;
    assert_eq!(permissions.len(), 1);
    let (stored, blocked) = permissions.first().expect("one permission row");
    assert_eq!(stored, "key-permission");
    assert_eq!(blocked, &[String::from("get_weather")]);
    let attached = harness
        .scope_permission(TOKEN_PERMISSION_SQL, &hashed)
        .await;
    assert_eq!(attached.as_deref(), Some("key-permission"));
    harness.close().await;
}

#[tokio::test]
async fn team_reuses_existing_permission() {
    let harness = Harness::start().await;
    harness.execute(TEAM_INSERT_SQL, &[&"team-taken"]).await;
    harness.insert_permission("perm-taken").await;
    harness
        .execute(TEAM_ATTACH_FIXTURE_SQL, &[&"team-taken", &"perm-taken"])
        .await;
    harness.execute(REJECT_INSERT_FUNCTION_SQL, &[]).await;
    harness.execute(REJECT_INSERT_TRIGGER_SQL, &[]).await;
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"get_weather","input_policy":"blocked","team_id":"team-taken"}"#),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "betterlite answered {}",
        reply.body_text()
    );
    let permissions = harness.permissions().await;
    assert_eq!(permissions.len(), 1);
    let (stored, blocked) = permissions.first().expect("one permission row");
    assert_eq!(stored, "perm-taken");
    assert_eq!(blocked, &[String::from("get_weather")]);
    let attached = harness
        .scope_permission(TEAM_PERMISSION_SQL, "team-taken")
        .await;
    assert_eq!(attached.as_deref(), Some("perm-taken"));
    harness.close().await;
}

#[tokio::test]
async fn refresh_failure_keeps_write() {
    let harness = Harness::start().await;
    harness.registry.lock().expect("the registry").initialized = true;
    harness.execute(HIDE_PERMISSION_TABLE_SQL, &[]).await;
    let context = caller("user-7");
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"get_weather","input_policy":"blocked"}"#),
        Some(&context),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "betterlite answered {}",
        reply.body_text()
    );
    let client = harness.pool.get().await.expect("a fixture connection");
    let row = client
        .query_one(TOOL_ROW_SQL, &[&"get_weather"])
        .await
        .expect("the policy write persists");
    assert_eq!(row.get::<_, String>(0), "blocked");
    assert_eq!(row.get::<_, String>(1), "untrusted");
    assert_eq!(row.get::<_, Option<String>>(2).as_deref(), Some("user-7"));
    harness.close().await;
}

// The team and a seeded tool, then a view whose filter answers SQLSTATE 08006 on its first call only, so the refresh's first tool read fails as a dropped connection does.
const FAIL_FIRST_TOOL_READ_SQL: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id) VALUES ('team-retry');
INSERT INTO "LiteLLM_ToolTable" (tool_id, tool_name) VALUES ('tool-seeded', 'seeded_tool');
CREATE SEQUENCE tool_reads;
CREATE FUNCTION fail_first_tool_read() RETURNS boolean AS $$
BEGIN
    IF nextval('tool_reads') = 1 THEN
        RAISE EXCEPTION 'transient database connection failure' USING ERRCODE = '08006';
    END IF;
    RETURN true;
END;
$$ LANGUAGE plpgsql;
ALTER TABLE "LiteLLM_ToolTable" RENAME TO original_tools;
CREATE VIEW "LiteLLM_ToolTable" AS SELECT * FROM original_tools WHERE fail_first_tool_read();
"#;
const RETRY_POLICY: &str =
    r#"{"tool_name":"get_weather","input_policy":"blocked","team_id":"team-retry"}"#;
const TOOL_READS_SQL: &str = "SELECT last_value FROM tool_reads";

// A scoped update writes no tool row, so the view's counter sees only the refresh's tool reads.
#[tokio::test]
async fn tool_policy_refresh_retries_through_the_state_reconnect() {
    let harness = Harness::start().await;
    let client = harness.pool.get().await.expect("a fixture connection");
    client
        .batch_execute(FAIL_FIRST_TOOL_READ_SQL)
        .await
        .expect("the failing view installs");
    harness.registry.lock().expect("the registry").initialized = true;
    let (pool, reconnect) = harness.serving();
    let unavailable = &reconnect.policy.engine().availability.writer_unavailable;
    unavailable.store(true, Ordering::SeqCst);
    let router = routes(policy_state(
        Some(Arc::new(pool.store())),
        Arc::clone(&harness.registry),
        Some(Arc::clone(&reconnect)),
    ));
    let reply = send(
        router,
        Method::POST,
        "/v1/tool/policy",
        Some(RETRY_POLICY),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let attached = harness
        .scope_permission(TEAM_PERMISSION_SQL, "team-retry")
        .await
        .expect("the team carries a permission");
    assert_refreshed(&harness.registry.lock().unwrap(), &attached);
    let reads = client.query_one(TOOL_READS_SQL, &[]).await.unwrap();
    assert_eq!(reads.get::<_, i64>(0), 2);
    assert!(!unavailable.load(Ordering::SeqCst));
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 0);
    drop(client);
    pool.close();
    harness.close().await;
}

// A global update leaves permissions untouched until the second phase of the refresh.
const FAIL_PERMISSION_READ: &str = r#"
INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, blocked_tools)
    VALUES ('existing', ARRAY['private']);
CREATE SEQUENCE permission_reads;
CREATE FUNCTION read_permission() RETURNS boolean LANGUAGE plpgsql AS $$
BEGIN
    IF nextval('permission_reads') = 1 THEN
        RAISE EXCEPTION 'transient database failure' USING ERRCODE = '08006';
    END IF;
    RETURN true;
END;
$$;
ALTER TABLE "LiteLLM_ObjectPermissionTable" RENAME TO original_permissions;
CREATE VIEW "LiteLLM_ObjectPermissionTable" AS SELECT * FROM original_permissions WHERE read_permission();
"#;

#[tokio::test]
async fn global_update_retries_the_permission_read_after_loading_tools() {
    let harness = Harness::start().await;
    let client = harness.pool.get().await.unwrap();
    client.batch_execute(FAIL_PERMISSION_READ).await.unwrap();
    harness.registry.lock().unwrap().initialized = true;
    let (pool, reconnect) = harness.serving();
    let router = routes(policy_state(
        Some(Arc::new(pool.store())),
        Arc::clone(&harness.registry),
        Some(reconnect),
    ));
    let reply = send(
        router,
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"lookup","output_policy":"trusted"}"#),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let reads = client
        .query_one("SELECT last_value FROM permission_reads", &[])
        .await
        .unwrap();
    assert_eq!(reads.get::<_, i64>(0), 2);
    let (output_policy, blocked) = {
        let registry = harness.registry.lock().unwrap();
        (
            registry.output_policies["lookup"],
            registry.blocked_tools_by_permission["existing"].clone(),
        )
    };
    assert_eq!(output_policy, ToolOutputPolicy::Trusted);
    assert_eq!(blocked, ["private"]);
    drop(client);
    pool.close();
    harness.close().await;
}

fn assert_refreshed(registry: &ToolPolicyRegistry, permission: &str) {
    assert_eq!(
        registry.blocked_tools_by_permission[permission],
        ["get_weather"]
    );
    assert_eq!(
        registry.input_policies["seeded_tool"],
        ToolInputPolicy::Untrusted
    );
    assert_eq!(
        registry.output_policies["seeded_tool"],
        ToolOutputPolicy::Untrusted
    );
}

#[tokio::test]
async fn uninitialized_registry_skips_both_reads() {
    let harness = Harness::start().await;
    harness.execute(HIDE_PERMISSION_TABLE_SQL, &[]).await;
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"get_weather","input_policy":"blocked"}"#),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    assert_eq!(
        *harness.registry.lock().unwrap(),
        ToolPolicyRegistry::default()
    );
    harness.close().await;
}

// LiteLLM allocates the scope's permission before the change helper rejects the empty tool name.
#[tokio::test]
async fn empty_tool_name_allocates_then_fails() {
    let harness = Harness::start().await;
    harness
        .execute(TEAM_INSERT_SQL, &[&"team-empty-name"])
        .await;
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"","input_policy":"blocked","team_id":"team-empty-name"}"#),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "betterlite answered {}",
        reply.body_text()
    );
    assert_eq!(
        reply.detail(),
        "Failed to update policy override for tool ''"
    );
    let permissions = harness.permissions().await;
    assert_eq!(permissions.len(), 1);
    assert_eq!(
        harness
            .scope_permission(TEAM_PERMISSION_SQL, "team-empty-name")
            .await
            .as_deref(),
        permissions.first().map(|(stored, _)| stored.as_str())
    );
    harness.close().await;
}

#[tokio::test]
async fn global_write_failure_answers_500() {
    let harness = Harness::start().await;
    harness.execute(DROP_TOOL_TABLE_SQL, &[]).await;
    let reply = send(
        harness.router(),
        Method::POST,
        "/v1/tool/policy",
        Some(r#"{"tool_name":"get_weather","input_policy":"blocked"}"#),
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "betterlite answered {}",
        reply.body_text()
    );
    assert_eq!(
        reply.detail(),
        "Failed to update policy for tool 'get_weather'"
    );
    harness.close().await;
}

#[tokio::test]
async fn composed_paths_are_unique() {
    let router = routes(policy_state(
        None,
        Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        None,
    ));
    let policy = send(router.clone(), Method::POST, "/v1/tool/policy", None, None).await;
    assert_eq!(policy.status, StatusCode::UNPROCESSABLE_ENTITY);
    // The static write path keeps its POST-only handler; LiteLLM would route this GET into get_tool (B1607).
    let policy_get = send(router.clone(), Method::GET, "/v1/tool/policy", None, None).await;
    assert_eq!(policy_get.status, StatusCode::METHOD_NOT_ALLOWED);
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
    // The dispatcher serves the reads now, so the bare name reaches the tool table with no database behind it.
    let report = send(router, Method::GET, "/v1/tool/get_weather", None, None).await;
    assert_eq!(report.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        report.detail(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[rstest]
fn replays_the_tool_policy_request_corpus(
    #[files("fuzz/corpus/tool_policy_request/*")] path: PathBuf,
) {
    let bytes = read(path).expect("a corpus file");
    drop(decode_tool_policy(&bytes));
    drop(decode_override_query(&bytes));
}

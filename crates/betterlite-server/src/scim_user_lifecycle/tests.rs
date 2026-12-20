#![cfg(test)]

use crate::auth::route_match::admit;
use crate::proxy_config_state::state::ProxyConfigState;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server_management::scim_records::lax_bool::ScimBool;
use betterlite_server_management::scim_records::user::{Active, User};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::profile::role_settings;
use super::{COLLECTION, routes};
use crate::routes::tests::{empty_config, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::audit_sink;
use crate::state::{ServerState, auth_key_lookup};
use betterlite_auth::auth_user_lookup::cache::UserCache as _;
use betterlite_config::scim_role_settings::ScimUserRole;
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use tokio_util::task::TaskTracker;

const ACCOUNT: &str = "/scim/v2/Users/original";
const SEED: &str = r#"
INSERT INTO "LiteLLM_UserTable" (user_id,user_email,user_role,sso_user_id,metadata)
VALUES ('original','first@example.com','proxy_admin','before','{"other":42}');
INSERT INTO "LiteLLM_TeamTable" (team_id,team_alias,members_with_roles)
VALUES ('one','First','[]'),('two','Second','[]');
INSERT INTO "LiteLLM_VerificationToken" (token,user_id,blocked,models,metadata)
VALUES ('token-a','original',false,'{}','{}'), ('token-b','original',true,'{}','{"manual":true}');
"#;
const UPSERT: &str = r#"{"schemas":[],"userName":"someone","emails":[{"value":"first@example.com"}],"name":{"givenName":"Jane"},"externalId":"changed","active":false,"groups":[{"value":"two"},{"value":"one"},{"value":"two"}]}"#;
const PROFILE: &str = r#"{"schemas":[],"userName":"foreign","id":"foreign","name":{"givenName":"Jane"},"emails":[{"value":"first@example.com"}],"externalId":"changed","active":false,"groups":[{"value":"one"}]}"#;
const FIRST_MEMBER: &str = r#"SELECT EXISTS(SELECT FROM "LiteLLM_TeamMembership" WHERE user_id='original' AND team_id='one')"#;
const UNCHANGED: &str = r#"SELECT user_alias IS NULL AND sso_user_id='before' AND metadata->>'other'='42' FROM "LiteLLM_UserTable" WHERE user_id='original'"#;
const BLOCKED: &str = r#"SELECT blocked AND metadata @> '{"scim_blocked":true}' FROM "LiteLLM_VerificationToken" WHERE token='token-a'"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    pool: Pool,
    app: Router,
    state: Arc<ServerState>,
    audit: TaskTracker,
}

impl Database {
    async fn open(admin: Option<&str>, settings: &str) -> Self {
        let url = Environment::parse_from(["scim"])
            .url
            .map(SecretString::from);
        let fixture = PostgresFixture::provision_with_statements(
            url.as_ref(),
            pinned_schema::statements().await.unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let address = fixture.options.url.expose_secret();
        let pool = Pool::builder(Manager::new(address.parse().unwrap(), NoTls))
            .build()
            .unwrap();
        let state = server(address, &pool, admin, settings);
        let audit = TaskTracker::new();
        let _parts = audit_sink::Slot::parts_with_tracker(&state, &audit);
        let _auth = auth_key_lookup::Slot::install(&state).await.unwrap();
        let app = routes(&state)
            .layer(Extension(principal()))
            .layer(Extension(audit.clone()));
        let db = Self {
            fixture,
            pool,
            app,
            state,
            audit,
        };
        db.execute(SEED).await;
        db
    }

    async fn execute(&self, sql: &str) {
        let client = self.pool.get().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    async fn flag(&self, sql: &str) -> bool {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, &[]).await.unwrap().get(0)
    }

    async fn close(self) {
        self.audit.close();
        self.audit.wait().await;
        self.state.auth_key_lookup.tasks.close();
        self.state.auth_key_lookup.tasks.wait().await;
        drop(self.app);
        drop(self.state);
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

fn server(address: &str, pool: &Pool, admin: Option<&str>, extra: &str) -> Arc<ServerState> {
    let env = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  database_url: {address}\n  master_key: test-master\n{extra}"
    ))
    .unwrap();
    let executor = chat_executor(&config, &env, StdRng::seed_from_u64(2)).unwrap();
    let mut parts = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        env,
    )
    .unwrap();
    parts.db = Some(Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    }));
    if let Some(group) = admin {
        let mut settings = ProxyConfigState::new(PathBuf::new(), false);
        settings
            .litellm_settings
            .insert("scim_admin_group", JsonValue::String(group.to_owned()))
            .unwrap();
        parts.proxy_config = Arc::new(settings);
    }
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(parts),
    ))
}

fn principal() -> UserAPIKeyAuth {
    let fields = BTreeMap::from([(
        "user_role".to_owned(),
        JsonData::String("proxy_admin".to_owned()),
    )]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

async fn send(app: &Router, method: &str, path: &str, body: &str, status: StatusCode) -> Bytes {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/scim+json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let actual = response.status();
    if actual == StatusCode::CREATED || actual == StatusCode::OK {
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/scim+json"
        );
    }
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert_eq!(actual, status, "{bytes:?}");
    bytes
}

#[tokio::test]
async fn conflict_precedes_email() {
    let db = Database::open(None, "").await;
    db.execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id) VALUES ('someone')"#)
        .await;
    let result = send(&db.app, "POST", COLLECTION, UPSERT, StatusCode::CONFLICT).await;
    assert_eq!(
        result.as_ref(),
        br#"{"detail":{"error":"User already exists with username: someone"}}"#
    );
    assert!(db.flag(UNCHANGED).await);
    assert!(!db.flag(FIRST_MEMBER).await);
    db.close().await;
}

#[tokio::test]
async fn email_keeps_identity() {
    let db = Database::open(None, "").await;
    let bytes = send(&db.app, "POST", COLLECTION, UPSERT, StatusCode::CREATED).await;
    let user: User = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(user.id.as_deref(), Some("original"));
    assert_eq!(user.active, Active::Sent(ScimBool(true)));
    assert_eq!(
        user.groups
            .unwrap()
            .iter()
            .map(|group| group.value.as_str())
            .collect::<Vec<_>>(),
        ["two", "one"]
    );
    assert!(db.flag(FIRST_MEMBER).await);
    assert!(db.flag(r#"SELECT sso_user_id='before' AND user_alias='Jane' AND user_role='proxy_admin' AND teams=ARRAY['two','one'] AND NOT metadata ? 'other' AND NOT metadata ? 'scim_active' FROM "LiteLLM_UserTable" WHERE user_id='original'"#).await);
    assert!(
        db.flag(r#"SELECT count(*)=1 FROM "LiteLLM_UserTable""#)
            .await
    );
    db.close().await;
}

#[tokio::test]
async fn profile_role_and_membership() {
    let db = Database::open(Some("ops"), "").await;
    db.execute(r#"UPDATE "LiteLLM_UserTable" SET teams=ARRAY['one']"#)
        .await;
    let body = r#"{"schemas":[],"emails":[{"value":"first@example.com"}]}"#;
    send(&db.app, "POST", COLLECTION, body, StatusCode::CREATED).await;
    assert!(db.flag(r#"SELECT teams=ARRAY['one'] AND user_role='internal_user_viewer' FROM "LiteLLM_UserTable""#).await);
    let promoted = r#"{"schemas":[],"groups":[{"value":"one","display":"ops"},{"value":"one"}]}"#;
    send(&db.app, "PUT", ACCOUNT, promoted, StatusCode::OK).await;
    send(
        &db.app,
        "PUT",
        ACCOUNT,
        r#"{"schemas":[],"groups":[]}"#,
        StatusCode::OK,
    )
    .await;
    assert!(db.flag(r#"SELECT user_role='proxy_admin' AND teams=ARRAY['one','one'] AND sso_user_id IS NULL AND user_email IS NULL FROM "LiteLLM_UserTable""#).await);
    send(&db.app, "PUT", ACCOUNT, PROFILE, StatusCode::OK).await;
    assert!(
        db.flag(r#"SELECT user_role='internal_user_viewer' FROM "LiteLLM_UserTable""#)
            .await
    );
    db.close().await;
}

#[rstest]
#[case::absent(r#"{"schemas":[]}"#)]
#[case::empty(r#"{"schemas":[],"userName":""}"#)]
#[tokio::test]
async fn fresh_uuid(#[case] body: &str) {
    let db = Database::open(None, "").await;
    let bytes = send(&db.app, "POST", COLLECTION, body, StatusCode::CREATED).await;
    let user: User = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        Uuid::parse_str(&user.id.unwrap())
            .unwrap()
            .get_version_num(),
        4
    );
    db.close().await;
}

#[tokio::test]
async fn create_and_enroll() {
    let db = Database::open(Some("one"), "").await;
    let body = r#"{"schemas":[],"userName":"new","emails":[{"value":"new@example.com"}],"active":false,"externalId":"ext","groups":[{"value":"one"}],"roles":[],"name":{"givenName":"Alex","familyName":"Lee"}}"#;
    let bytes = send(&db.app, "POST", COLLECTION, body, StatusCode::CREATED).await;
    let user: User = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(user.id.as_deref(), Some("new"));
    assert_eq!(user.active, Active::Sent(ScimBool(true)));
    assert_eq!(user.groups.unwrap()[0].display.as_deref(), Some("First"));
    assert_eq!(user.name.unwrap().family_name.as_deref(), Some("Lee"));
    assert!(user.roles.is_none());
    assert!(db.flag(r#"SELECT sso_user_id IS NULL AND NOT metadata ? 'scim_active' AND metadata->'scim_roles'='[]'::jsonb AND user_role='proxy_admin' AND user_alias='Alex' FROM "LiteLLM_UserTable" WHERE user_id='new'"#).await);
    assert!(
        !db.flag(r#"SELECT EXISTS(SELECT FROM "LiteLLM_VerificationToken" WHERE user_id='new')"#)
            .await
    );
    db.close().await;
}

#[tokio::test]
async fn active_transitions() {
    let db = Database::open(None, "").await;
    let bytes = send(&db.app, "PUT", ACCOUNT, PROFILE, StatusCode::OK).await;
    let user: User = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(user.id.as_deref(), Some("original"));
    assert_eq!(user.active, Active::Sent(ScimBool(false)));
    assert!(db.flag(BLOCKED).await);
    assert!(db.flag(r#"SELECT user_role='proxy_admin' AND user_alias='Jane' AND sso_user_id='changed' AND NOT metadata ? 'other' FROM "LiteLLM_UserTable""#).await);
    let omitted = send(&db.app, "PUT", ACCOUNT, r#"{"schemas":[]}"#, StatusCode::OK).await;
    let kept: User = serde_json::from_slice(&omitted).unwrap();
    assert_eq!(kept.active, Active::Sent(ScimBool(false)));
    assert_eq!(kept.groups.unwrap()[0].value, "one");
    assert!(db.flag(BLOCKED).await);
    send(
        &db.app,
        "PUT",
        ACCOUNT,
        r#"{"schemas":[],"active":true}"#,
        StatusCode::OK,
    )
    .await;
    assert!(db.flag(r#"SELECT NOT blocked AND NOT metadata ? 'scim_blocked' FROM "LiteLLM_VerificationToken" WHERE token='token-a'"#).await);
    assert!(db.flag(r#"SELECT blocked AND metadata ? 'manual' FROM "LiteLLM_VerificationToken" WHERE token='token-b'"#).await);
    db.close().await;
}

#[tokio::test]
async fn no_transition_keeps_keys() {
    let db = Database::open(None, "").await;
    db.execute(r#"UPDATE "LiteLLM_VerificationToken" SET metadata='{"scim_blocked":true}' WHERE token='token-b'"#).await;
    send(
        &db.app,
        "PUT",
        ACCOUNT,
        r#"{"schemas":[],"active":true}"#,
        StatusCode::OK,
    )
    .await;
    assert!(
        db.flag(r#"SELECT blocked FROM "LiteLLM_VerificationToken" WHERE token='token-b'"#)
            .await
    );
    db.execute(r#"UPDATE "LiteLLM_UserTable" SET metadata='{"scim_active":false}'"#)
        .await;
    send(
        &db.app,
        "PUT",
        ACCOUNT,
        r#"{"schemas":[],"active":false}"#,
        StatusCode::OK,
    )
    .await;
    assert!(!db.flag(BLOCKED).await);
    db.close().await;
}

#[tokio::test]
async fn delete_revokes_key() {
    let db = Database::open(None, "").await;
    let bytes = send(&db.app, "DELETE", ACCOUNT, "", StatusCode::NO_CONTENT).await;
    assert!(bytes.is_empty());
    assert!(db.flag(BLOCKED).await);
    assert!(
        !db.flag(r#"SELECT EXISTS(SELECT FROM "LiteLLM_UserTable")"#)
            .await
    );
    db.close().await;
}

#[rstest]
#[case::delete("DELETE")]
#[case::put("PUT")]
#[tokio::test]
async fn missing_user(#[case] method: &str) {
    let db = Database::open(None, "").await;
    let bytes = send(
        &db.app,
        method,
        "/scim/v2/Users/absent",
        r#"{"schemas":[]}"#,
        StatusCode::NOT_FOUND,
    )
    .await;
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["code"], "404");
    assert!(body["error"]["param"].is_null());
    db.close().await;
}

#[tokio::test]
async fn failed_create() {
    let db = Database::open(None, "").await;
    db.execute(r#"ALTER TABLE "LiteLLM_UserTable" ADD CHECK (user_id <> 'new')"#)
        .await;
    send(
        &db.app,
        "POST",
        COLLECTION,
        r#"{"schemas":[],"userName":"new"}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(
        db.flag(r#"SELECT count(*)=1 FROM "LiteLLM_UserTable""#)
            .await
    );
    db.close().await;
}

#[tokio::test]
async fn failed_enrollment_keeps_user() {
    let db = Database::open(None, "").await;
    db.execute(r#"ALTER TABLE "LiteLLM_TeamMembership" ADD CHECK (user_id <> 'new')"#)
        .await;
    let body = r#"{"schemas":[],"userName":"new","groups":[{"value":"one"}]}"#;
    let bytes = send(&db.app, "POST", COLLECTION, body, StatusCode::CREATED).await;
    let user: User = serde_json::from_slice(&bytes).unwrap();
    assert!(user.groups.unwrap().is_empty());
    assert!(db.flag(r#"SELECT user_role='internal_user_viewer' FROM "LiteLLM_UserTable" WHERE user_id='new'"#).await);
    db.close().await;
}

#[rstest]
#[case::post("POST", COLLECTION)]
#[case::put("PUT", ACCOUNT)]
#[tokio::test]
async fn roster_fault_prevents_profile(#[case] method: &str, #[case] path: &str) {
    let db = Database::open(None, "").await;
    db.execute(r#"ALTER TABLE "LiteLLM_TeamMembership" ADD CHECK (team_id <> 'one')"#)
        .await;
    send(
        &db.app,
        method,
        path,
        UPSERT,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(!db.flag(FIRST_MEMBER).await);
    assert!(db.flag(r#"SELECT EXISTS(SELECT FROM "LiteLLM_TeamMembership" WHERE user_id='original' AND team_id='two')"#).await);
    assert!(db.flag(UNCHANGED).await);
    db.close().await;
}

#[rstest]
#[case::post("POST", COLLECTION)]
#[case::put("PUT", ACCOUNT)]
#[tokio::test]
async fn profile_fault_keeps_roster(#[case] method: &str, #[case] path: &str) {
    let db = Database::open(None, "").await;
    db.execute(r#"ALTER TABLE "LiteLLM_UserTable" ADD CHECK (user_alias IS NULL)"#)
        .await;
    send(
        &db.app,
        method,
        path,
        PROFILE,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(db.flag(FIRST_MEMBER).await);
    assert!(db.flag(UNCHANGED).await);
    assert!(!db.flag(BLOCKED).await);
    db.close().await;
}

#[tokio::test]
async fn key_fault_after_replacement() {
    let db = Database::open(None, "").await;
    let composed = auth_key_lookup::Slot::composed(&db.state.auth_key_lookup).unwrap();
    let lookups = ScimLookups {
        store: db.state.shared.db.as_deref().unwrap(),
    };
    let original = lookups.check_user_exists("original").await.unwrap();
    let cache = &composed.cache;
    cache.write("original", &original, 600.0).await.unwrap();
    cache.write("other", &original, 600.0).await.unwrap();
    assert!(cache.read("original").await.unwrap().is_some());
    db.execute(
        r#"ALTER TABLE "LiteLLM_VerificationToken" ADD CHECK (token <> 'token-a' OR NOT blocked)"#,
    )
    .await;
    send(
        &db.app,
        "PUT",
        ACCOUNT,
        r#"{"schemas":[],"externalId":"changed","active":false}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;

    assert!(db.flag(r#"SELECT metadata->>'scim_active'='false' AND sso_user_id='changed' FROM "LiteLLM_UserTable" WHERE user_id='original'"#).await);
    assert!(!db.flag(BLOCKED).await);
    assert!(cache.read("original").await.unwrap().is_none());
    assert!(cache.read("other").await.unwrap().is_some());
    drop(composed);
    db.close().await;
}

#[tokio::test]
async fn authentication_and_validation() {
    let app = routes(&state_for(&empty_config()));
    send(&app, "POST", COLLECTION, "{}", StatusCode::UNAUTHORIZED).await;
    send(&app, "PUT", ACCOUNT, "{}", StatusCode::UNAUTHORIZED).await;
    send(&app, "DELETE", ACCOUNT, "", StatusCode::UNAUTHORIZED).await;
    let authorized = app
        .layer(Extension(principal()))
        .layer(Extension(TaskTracker::new()));
    let missing = send(
        &authorized,
        "POST",
        COLLECTION,
        "{}",
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let issue: JsonValue = serde_json::from_slice(&missing).unwrap();
    assert_eq!(issue["detail"][0]["loc"][1], "schemas");
    assert_eq!(issue["detail"][0]["type"], "missing");
    send(
        &authorized,
        "PUT",
        ACCOUNT,
        r#"{"schemas":[],"active":"perhaps"}"#,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
}

#[tokio::test]
async fn no_database() {
    let authorized = routes(&state_for(&empty_config()))
        .layer(Extension(principal()))
        .layer(Extension(TaskTracker::new()));
    let response = send(
        &authorized,
        "POST",
        COLLECTION,
        r#"{"schemas":[]}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(
        response.as_ref(),
        br#"{"detail":{"error":"No database connected"}}"#
    );
    let replaced = send(
        &authorized,
        "PUT",
        ACCOUNT,
        r#"{"schemas":[]}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    let deleted = send(
        &authorized,
        "DELETE",
        ACCOUNT,
        "",
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(replaced, deleted);
    let failure: JsonValue = serde_json::from_slice(&replaced).unwrap();
    assert_eq!(failure["error"]["type"], "internal_server_error");
    assert_eq!(failure["error"]["code"], "500");
    assert!(failure["error"]["param"].is_null());
}

#[tokio::test]
async fn defaults_and_audit() {
    let settings = "litellm_settings:\n  store_audit_logs: true\n  default_internal_user_params:\n    user_role: internal_user\n    organizations: [org]\n    object_permission: {mcp_servers: []}\n";
    let db = Database::open(None, settings).await;
    db.execute(r#"
        INSERT INTO "LiteLLM_BudgetTable" (budget_id,created_by,updated_by) VALUES ('budget','test','test');
        INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,models,created_by,updated_by)
            VALUES ('org','Org','budget','{}','test','test');"#).await;
    send(
        &db.app,
        "POST",
        COLLECTION,
        r#"{"schemas":[],"userName":"enrolled"}"#,
        StatusCode::CREATED,
    )
    .await;
    db.audit.close();
    db.audit.wait().await;
    assert!(db.flag(r#"SELECT user_role='internal_user' AND object_permission_id IS NOT NULL FROM "LiteLLM_UserTable" WHERE user_id='enrolled'"#).await);
    assert!(db.flag(r#"SELECT EXISTS(SELECT FROM "LiteLLM_AuditLog" WHERE object_id='enrolled' AND action='created')"#).await);
    assert!(db.flag(r#"SELECT EXISTS(SELECT FROM "LiteLLM_OrganizationMembership" WHERE user_id='enrolled' AND organization_id='org')"#).await);
    db.close().await;
}

#[tokio::test]
async fn permission_fault() {
    let settings = "litellm_settings:\n  default_internal_user_params:\n    object_permission: {mcp_servers: []}\n";
    let db = Database::open(None, settings).await;
    db.execute(r#"ALTER TABLE "LiteLLM_ObjectPermissionTable" ADD CHECK (false)"#)
        .await;
    send(
        &db.app,
        "POST",
        COLLECTION,
        r#"{"schemas":[],"userName":"new"}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(
        db.flag(r#"SELECT count(*)=1 FROM "LiteLLM_UserTable""#)
            .await
    );
    db.close().await;
}

#[tokio::test]
async fn removal_precedes_replacement() {
    let db = Database::open(None, "").await;
    send(&db.app, "POST", COLLECTION, UPSERT, StatusCode::CREATED).await;
    db.execute(r#"ALTER TABLE "LiteLLM_UserTable" ADD CHECK (sso_user_id <> 'changed')"#)
        .await;
    send(
        &db.app,
        "PUT",
        ACCOUNT,
        PROFILE,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(db.flag(FIRST_MEMBER).await);
    assert!(!db.flag(r#"SELECT EXISTS(SELECT FROM "LiteLLM_TeamMembership" WHERE user_id='original' AND team_id='two')"#).await);
    assert!(!db.flag(BLOCKED).await);
    send(&db.app, "DELETE", ACCOUNT, "", StatusCode::NO_CONTENT).await;
    assert!(!db.flag(FIRST_MEMBER).await);
    assert!(
        db.flag(
            r#"SELECT jsonb_typeof(members_with_roles)='string' AND (members_with_roles #>> '{}')::jsonb='[]'::jsonb FROM "LiteLLM_TeamTable" WHERE team_id='one'"#
        )
        .await
    );
    db.close().await;
}

#[tokio::test]
async fn exact_email_match() {
    let db = Database::open(None, "").await;
    let body = r#"{"schemas":[],"userName":"second","emails":[{"value":"First@example.com"}]}"#;
    let bytes = send(&db.app, "POST", COLLECTION, body, StatusCode::CONFLICT).await;
    let error: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error["error"]["code"], "409");
    assert!(db.flag(UNCHANGED).await);
    db.close().await;
}

#[rstest]
#[case::absent("", "missing", r#"["body"]"#)]
#[case::null("null", "missing", r#"["body"]"#)]
#[case::syntax("{?", "json_invalid", r#"["body",1]"#)]
#[case::truncated("{", "json_invalid", r#"["body",1]"#)]
#[case::second_line("{\n?", "json_invalid", r#"["body",2]"#)]
#[case::characters("{\"userName\":\"\u{e9}\"?", "json_invalid", r#"["body",15]"#)]
#[case::trailing(r#"{"schemas":[]} x"#, "json_invalid", r#"["body",15]"#)]
#[case::active(
    r#"{"schemas":[],"active":"perhaps"}"#,
    "bool_parsing",
    r#"["body","active"]"#
)]
#[case::primary(
    r#"{"schemas":[],"emails":[{"value":"user@example.com","primary":"perhaps"}]}"#,
    "bool_parsing",
    r#"["body","emails",0,"primary"]"#
)]
#[case::name(
    r#"{"schemas":[],"userName":34}"#,
    "string_type",
    r#"["body","userName"]"#
)]
#[case::list(r#"{"schemas":false}"#, "list_type", r#"["body","schemas"]"#)]
#[case::missing(
    r#"{"schemas":[],"groups":[{}]}"#,
    "missing",
    r#"["body","groups",0,"value"]"#
)]
#[tokio::test]
async fn invalid_field(#[case] input: &str, #[case] kind: &str, #[case] loc: &str) {
    let app = routes(&state_for(&empty_config()))
        .layer(Extension(principal()))
        .layer(Extension(TaskTracker::new()));
    let response = send(
        &app,
        "POST",
        COLLECTION,
        input,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let error: JsonValue = serde_json::from_slice(&response).unwrap();
    let expected: JsonValue = serde_json::from_str(loc).unwrap();
    assert_eq!(error["detail"][0]["type"], kind);
    assert_eq!(error["detail"][0]["loc"], expected);
}

#[rstest]
#[case::post("POST", COLLECTION)]
#[case::put("PUT", ACCOUNT)]
#[tokio::test]
async fn failed_removal(#[case] method: &str, #[case] path: &str) {
    let db = Database::open(None, "").await;
    send(&db.app, "POST", COLLECTION, UPSERT, StatusCode::CREATED).await;
    db.execute(r#"ALTER TABLE "LiteLLM_TeamTable" ADD CHECK (team_id<>'two' OR jsonb_array_length(members_with_roles)>0)"#).await;
    send(
        &db.app,
        method,
        path,
        PROFILE,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(db.flag(r#"SELECT sso_user_id='before' AND NOT metadata ? 'scim_active' FROM "LiteLLM_UserTable" WHERE user_id='original'"#).await);
    assert!(!db.flag(BLOCKED).await);
    db.close().await;
}

#[tokio::test]
async fn delete_failure_keeps_user() {
    let db = Database::open(None, "").await;
    db.execute(
        r#"ALTER TABLE "LiteLLM_VerificationToken" ADD CHECK (token <> 'token-a' OR NOT blocked)"#,
    )
    .await;
    let bytes = send(
        &db.app,
        "DELETE",
        ACCOUNT,
        "",
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    let failure: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(failure["error"]["type"], "internal_server_error");
    assert_eq!(failure["error"]["code"], "500");
    assert!(db.flag(UNCHANGED).await);
    assert!(!db.flag(BLOCKED).await);
    db.close().await;
}

#[tokio::test]
async fn permission_survives_user_fault() {
    let settings = "litellm_settings:\n  default_internal_user_params:\n    object_permission: {mcp_servers: []}\n";
    let db = Database::open(None, settings).await;
    db.execute(r#"ALTER TABLE "LiteLLM_UserTable" ADD CHECK (user_id <> 'new')"#)
        .await;
    send(
        &db.app,
        "POST",
        COLLECTION,
        r#"{"schemas":[],"userName":"new"}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(
        db.flag(r#"SELECT EXISTS(SELECT FROM "LiteLLM_ObjectPermissionTable")"#)
            .await
    );
    assert!(
        db.flag(r#"SELECT count(*)=1 FROM "LiteLLM_UserTable""#)
            .await
    );
    db.close().await;
}

#[test]
fn reads_live_role_settings() {
    let mut proxy = ProxyConfigState::new(PathBuf::new(), false);
    proxy
        .litellm_settings
        .insert("scim_upsert_user", JsonValue::Bool(false))
        .unwrap();
    proxy
        .litellm_settings
        .insert("scim_admin_group", JsonValue::String("owners".to_owned()))
        .unwrap();
    proxy
        .general_settings
        .insert(
            "default_internal_user_params",
            serde_json::from_str(r#"{"user_role":"internal_user"}"#).unwrap(),
        )
        .unwrap();
    let live = role_settings(&proxy, None).unwrap();
    assert!(!live.scim_upsert_user);
    assert_eq!(live.scim_admin_group.as_deref(), Some("owners"));
    assert_eq!(live.default_user_role, Some(ScimUserRole::InternalUser));
    let configured = JsonData::String("proxy_admin_viewer".to_owned());
    let overridden = role_settings(&proxy, Some(&configured)).unwrap();
    assert_eq!(
        overridden.default_user_role,
        Some(ScimUserRole::ProxyAdminViewer)
    );
}

#[test]
fn invalid_role_settings_name_the_field() {
    let mut proxy = ProxyConfigState::new(PathBuf::new(), false);
    proxy
        .litellm_settings
        .insert("scim_admin_group", JsonValue::Bool(true))
        .unwrap();
    let invalid_group = role_settings(&proxy, None).unwrap_err();
    assert_eq!(
        invalid_group.to_string(),
        "invalid scalar at litellm_settings.scim_admin_group"
    );
    let empty = ProxyConfigState::new(PathBuf::new(), false);
    let invalid_role = role_settings(&empty, Some(&JsonData::Bool(true))).unwrap_err();
    assert_eq!(
        invalid_role.to_string(),
        "invalid scalar at general_settings.default_internal_user_params.user_role"
    );
}

#[rstest]
#[case::create("POST", "/scim/v2/Users", true)]
#[case::replace("PUT", "/scim/v2/Users/abc", true)]
#[case::delete("DELETE", "/scim/v2/Users/abc", true)]
#[case::patch("PATCH", "/scim/v2/Users/abc", false)]
#[case::post_resource("POST", "/scim/v2/Users/abc", false)]
#[case::delete_collection("DELETE", "/scim/v2/Users", false)]
#[case::empty("PUT", "/scim/v2/Users/", false)]
#[case::nested("DELETE", "/scim/v2/Users/a/b", false)]
#[case::group("POST", "/scim/v2/Groups", false)]
fn scim_user_write_admission(#[case] method: &str, #[case] path: &str, #[case] allowed: bool) {
    assert_eq!(admit(path, method).is_ok(), allowed);
}

#![cfg(test)]

use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_policy::records::db::PolicyDBResponse;
use betterlite_policy::registry::PolicySource;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyTable as _, PolicyVersionTableSource as _,
};
use betterlite_policy::validation::lookup::ModelRouter as _;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::versions::source;
use super::{GuardrailRouteState, mount, states};
use crate::auth::route_match::admit;
use crate::auth_context::testing::master_caller;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const VERSIONS: &str = "/policies/name/safety/versions";
const DELETE_ALL: &str = "/policies/name/safety/all-versions";
const ATTACHMENTS: &str = "/policies/attachments";

fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings: {{master_key: oracle-master}}\n{source}"
    ))
    .unwrap()
}

#[rstest]
#[case::list(Method::GET, "/policies/list")]
#[case::create(Method::POST, "/policies")]
#[case::read(Method::GET, "/policies/id-1")]
#[case::update(Method::PUT, "/policies/id-1")]
#[case::delete(Method::DELETE, "/policies/id-1")]
#[case::resolve(Method::GET, "/policies/id-1/resolved-guardrails")]
#[case::attachments(Method::GET, "/policies/attachments/list")]
#[case::attach(Method::POST, ATTACHMENTS)]
#[case::attachment(Method::GET, "/policies/attachments/item-1")]
#[case::detach(Method::DELETE, "/policies/attachments/item-1")]
#[case::versions(Method::GET, VERSIONS)]
#[case::draft(Method::POST, VERSIONS)]
#[case::status(Method::PUT, "/policies/id-1/status")]
#[case::compare(Method::GET, "/policies/compare")]
#[case::delete_all(Method::DELETE, DELETE_ALL)]
#[tokio::test]
async fn mount_requires_key(#[case] method: Method, #[case] path: &str) {
    let app = router(state_for(&config("")), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn mount_no_database() {
    let state = state_for(&config(""));
    let routes = GuardrailRouteState::new(&state);
    let (crud, versions) = states(&state, &routes);
    assert!(versions.is_none());
    assert!(crud.database.is_none());
    assert!(crud.validator.database.is_none());
    assert!(Arc::ptr_eq(&crud.policies, &state.shared.policy_registry));
    assert!(Arc::ptr_eq(
        &crud.attachments,
        &state.shared.attachment_registry
    ));
    let app = router(state, Router::new(), Router::new());
    let request = Request::get("/policies/compare?version_a=only")
        .header(header::AUTHORIZATION, "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    admit("/policies/name/safety/other", "GET").unwrap_err();
    admit("/policies/id-1/status/extra", "PUT").unwrap_err();
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Arc<ServerState>) {
    let url = Environment::parse_from(["policies"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    let loaded = config("");
    let executor = chat_executor(&loaded, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    memory.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    let state = ServerState::new(&loaded, Arc::new(executor), Arc::new(memory));
    (fixture, Arc::new(state))
}

async fn send(app: &Router, method: Method, path: &str, body: &'static str) -> Response {
    let request = Request::builder()
        .uri(path)
        .method(method)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

async fn create(app: &Router, path: &str, body: &'static str) -> PolicyDBResponse {
    let response = send(app, Method::POST, path, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn mount_shares_persistence() {
    let (fixture, state) = database().await;
    let routes = GuardrailRouteState::new(&state);
    let persistence = routes.policies.as_ref().unwrap();
    let (crud, versions) = states(&state, &routes);
    let service = versions.unwrap();
    assert!(Arc::ptr_eq(crud.database.as_ref().unwrap(), persistence));
    assert!(Arc::ptr_eq(&service.client.0, persistence));
    assert!(Arc::ptr_eq(&service.registry, &crud.policies));
    assert!(Arc::ptr_eq(&crud.policies, &persistence.registry));
    assert!(Arc::ptr_eq(&crud.attachments, &persistence.attachments));
    assert!(Arc::ptr_eq(
        &crud.validator.guardrails.runtime,
        &routes.runtime
    ));
    let before = Arc::strong_count(persistence);
    let app = mount(Router::new(), &state, &routes).layer(Extension(master_caller()));
    assert!(Arc::strong_count(persistence) > before);
    let body =
        r#"{"policy_name":"safety","guardrails_add":["redact"],"condition":{"model":"chat"}}"#;
    let policy = create(&app, "/policies", body).await;
    assert_eq!(
        service.registry.lock().unwrap().sources.get("safety"),
        Some(&PolicySource::Db)
    );
    let draft = create(&app, VERSIONS, "{}").await;
    assert_eq!(draft.parent_version_id, Some(policy.policy_id));
    assert_eq!(draft.version_status, "draft");
    assert_eq!(draft.version_number, 2_i32);
    assert_eq!(draft.guardrails_add, ["redact"]);
    assert_eq!(draft.condition, policy.condition);
    let deleted = send(&app, Method::DELETE, DELETE_ALL, "").await;
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(crud.policies.lock().unwrap().sources.get("safety"), None);
    drop(app);
    assert_eq!(Arc::strong_count(persistence), before);
    persistence
        .client
        .stores
        .writer
        .pool
        .as_ref()
        .unwrap()
        .close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn mount_checks_live_models() {
    let state = state_for(&config(""));
    let routes = GuardrailRouteState::new(&state);
    let (crud, _) = states(&state, &routes);
    assert!(crud.validator.check_model_exists("absent"));
    let models = crud.validator.router.as_ref().unwrap();
    assert!(models.has_pattern_deployments("absent").unwrap());
    let loaded = config(
        "
model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4o}
  - model_name: 'wild-*'
    litellm_params: {model: openai/gpt-4o-mini}
",
    );
    assert!(
        state
            .shared
            .router
            .install_from_config(&loaded, false, RouterConstruction::default())
            .unwrap()
    );
    assert!(crud.validator.check_model_exists("chat"));
    assert!(!models.has_model_name("wild-one").unwrap());
    assert!(crud.validator.check_model_exists("wild-one"));
    assert!(!crud.validator.check_model_exists("absent"));
}

#[tokio::test]
async fn mount_checks_aliases() {
    let (fixture, state) = database().await;
    let routes = GuardrailRouteState::new(&state);
    let pool = state.shared.db.as_ref().unwrap().pool.as_ref().unwrap();
    pool.get()
        .await
        .unwrap()
        .batch_execute(
            r#"
        INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, admins, members, models, updated_at)
        VALUES ('t1', 'team-one', '{}', '{}', '{}', now());
        INSERT INTO "LiteLLM_VerificationToken" (token, key_alias, models)
        VALUES ('row1', 'key-one', '{}');
    "#,
        )
        .await
        .unwrap();
    let app = mount(Router::new(), &state, &routes).layer(Extension(master_caller()));
    let policy = create(&app, "/policies", r#"{"policy_name":"safety"}"#).await;
    assert_eq!(policy.policy_name, "safety");
    let missing = r#"{"policy_name":"safety","teams":["t1"],"keys":["row1"]}"#;
    let denied = send(&app, Method::POST, ATTACHMENTS, missing).await;
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(denied.into_body(), 4096).await.unwrap();
    let message = from_utf8(&bytes).unwrap();
    assert!(message.contains("Team 't1' does not exist"));
    assert!(message.contains("Key 'row1' does not exist"));
    let valid = r#"{"policy_name":"safety","teams":["team-one"],"keys":["key-one"]}"#;
    let accepted = send(&app, Method::POST, ATTACHMENTS, valid).await;
    assert_eq!(accepted.status(), StatusCode::OK);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn mount_version_source_table() {
    let (fixture, state) = database().await;
    let routes = GuardrailRouteState::new(&state);
    let (_, versions) = states(&state, &routes);
    let table = versions.unwrap().client.policy_version_source_table();
    let data: PolicyClause = serde_json::from_str(
        r#"{
        "policy_name":"copy","version_number":7,"pipeline":{"steps":[]},
        "guardrails_remove":["pii"],"inherit":"parent"
    }"#,
    )
    .unwrap();
    let created = table.create(data.clone()).await.unwrap();
    assert_eq!(created.version_number, 7_i32);
    assert_eq!(created.inherit.as_deref(), Some("parent"));
    assert_eq!(created.guardrails_remove, Some(vec!["pii".to_owned()]));
    assert!(created.pipeline.is_some());
    let filter: PolicyClause = serde_json::from_str(r#"{"policy_name":"copy"}"#).unwrap();
    let found = table.find_unique(filter.clone()).await.unwrap();
    assert_eq!(found, Some(created));
    let patch = serde_json::from_str(r#"{"description":"changed"}"#).unwrap();
    let changed = table.update(filter.clone(), patch).await.unwrap();
    assert_eq!(changed.description.as_deref(), Some("changed"));
    assert_eq!(table.delete(filter.clone()).await.unwrap(), Some(changed));
    assert_eq!(table.find_unique(filter.clone()).await.unwrap(), None);
    let update: PolicyClause = serde_json::from_str(r#"{"is_latest":false}"#).unwrap();
    let count = table
        .update_many(filter.clone(), update.clone())
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(table.delete_many(filter.clone()).await.unwrap(), 0);
    table.create(data).await.unwrap();
    assert_eq!(table.update_many(filter.clone(), update).await.unwrap(), 1);
    assert_eq!(table.delete_many(filter).await.unwrap(), 1);
    let store = state.shared.db.as_ref().unwrap();
    store.pool.as_ref().unwrap().close();
    fixture.close_async().await.unwrap();
}

#[test]
fn mount_legacy_version_default() {
    let row = serde_json::from_str(
        r#"{
        "policy_name":"legacy","policy_id":"old",
        "created_at":"2026-01-02T00:00:00Z","updated_at":"2026-01-02T00:00:00Z"
    }"#,
    )
    .unwrap();
    let projected = source(row);
    assert_eq!(projected.version_number, 1_i32);
    assert_eq!(projected.policy_name, "legacy");
    assert_eq!(projected.policy_id, "old");
    assert!(projected.condition.is_none());
    assert!(projected.pipeline.is_none());
}

#![cfg(test)]

use std::collections::BTreeSet;
use std::ptr;
use std::sync::{Arc, Mutex};

use axum::body::{Bytes, to_bytes};
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::model_team_assignment::types::ModelEviction;
use betterlite_server_management::team_delete::error::{TeamDeleteError, TeamDeleteRejection};
use betterlite_server_management::team_delete::models::PostgresModelDeletion;
use betterlite_server_management::team_delete::ports::TeamModelDeletion as _;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::SecretString;
use tokio_postgres::NoTls;

use crate::routes::tests::{empty_config, state_for};
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

use super::delete_teams;
use super::engine::build;
use super::respond;

#[test]
fn delete_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let engine = build(&state);
    let audit = engine
        .audit
        .as_ref()
        .expect("a writer store makes the route audit");
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(&audit.sink, &parts.sink));
    assert!(Arc::ptr_eq(&audit.spawner, &parts.spawner));
    assert!(Arc::ptr_eq(&audit.key_audit.settings, &parts.settings));
    assert!(Arc::ptr_eq(&audit.key_audit.scheduler, &parts.scheduler));
}

#[test]
fn team_delete_engine_shares_the_server_values() {
    let state = state_for(&shared_config());
    let engine = build(&state);
    assert!(ptr::eq(
        &*engine.reconcile_lock,
        &*state.shared.model_reconcile_lock
    ));
    assert!(Arc::ptr_eq(
        &engine.eviction,
        &state.shared.model_sync.eviction
    ));
    let usage = engine.usage_redis.as_ref().map(Arc::as_ptr);
    assert_eq!(usage, state.shared.redis.usage.as_ref().map(Arc::as_ptr));
}

async fn with_dev_token(body: Bytes) -> Response {
    let state = state_for(&empty_config());
    let engine = Arc::new(build(&state));
    let token = constructed_identity(None, Some(UserRole::InternalUser), None).unwrap();
    Box::pin(delete_teams(
        State(engine),
        None,
        Some(Extension(token)),
        HeaderMap::new(),
        body,
    ))
    .await
}

async fn response_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn missing_caller_is_unauthorized() {
    let state = state_for(&empty_config());
    let engine = Arc::new(build(&state));
    let response = Box::pin(delete_teams(
        State(engine),
        None,
        None,
        HeaderMap::new(),
        Bytes::new(),
    ))
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn missing_database_is_internal_server_error() {
    let response = with_dev_token(Bytes::from_static(br#"{"team_ids":["team-1"]}"#)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = response_text(response).await;
    assert!(text.contains("No db connected"), "got {text}");
}

#[tokio::test]
async fn malformed_json_is_unprocessable() {
    let response = with_dev_token(Bytes::from_static(b"{")).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let text = response_text(response).await;
    assert!(text.contains("json_invalid"), "got {text}");
}

#[tokio::test]
async fn team_ids_must_be_a_list() {
    let response = with_dev_token(Bytes::from_static(br#"{"team_ids":"team-1"}"#)).await;
    let status = response.status();
    let text = response_text(response).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "got {text}");
    assert!(text.contains("list_type"), "got {text}");
    assert!(text.contains("\"team_ids\""), "got {text}");
}

#[tokio::test]
async fn team_id_items_must_be_strings() {
    let response = with_dev_token(Bytes::from_static(br#"{"team_ids":[1,"a"]}"#)).await;
    let status = response.status();
    let text = response_text(response).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "got {text}");
    assert!(text.contains("string_type"), "got {text}");
    assert!(text.contains(r#"["body","team_ids",0]"#), "got {text}");
}

#[tokio::test]
async fn delete_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let shared = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.invalidation))
        .expect("the installed slot hands out its writer");
    let invalidation = build(&state)
        .invalidation
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(&invalidation, &shared));
}

#[test]
fn rejection_errors_answer_with_their_status() {
    let error = TeamDeleteError::Rejection(TeamDeleteRejection::NoDatabase);
    let response = respond::respond_error(&error);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn unexpected_errors_answer_with_the_generic_status() {
    let error = TeamDeleteError::Database(DbError::NoDbConnected);
    let response = respond::respond_error(&error);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn facts_describe_the_rejection() {
    let error = TeamDeleteError::Rejection(TeamDeleteRejection::NoDatabase);
    let facts = respond::facts(&error);
    assert_eq!(facts.class_name, "HTTPException");
    assert_eq!(facts.status_code, Some(500));
    assert_eq!(facts.message.as_deref(), Some("No db connected"));
}

struct Recorder(Mutex<Vec<String>>);

impl ModelEviction for Recorder {
    fn remove_catalog_entries(&self, model_ids: &BTreeSet<String>) {
        let seen = format!("catalog:{model_ids:?}");
        self.0.lock().unwrap().push(seen);
    }

    fn delete_deployment(&self, model_id: &str) {
        self.0.lock().unwrap().push(format!("router:{model_id}"));
    }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const MODEL_SEED: &str = r#"INSERT INTO "LiteLLM_ProxyModelTable" (model_id, model_name, litellm_params, model_info, created_by, updated_by) VALUES ('m-a', 'model_name_team-a_gpt', '{}', '{"team_id":"team-a"}', 'seed', 'seed'), ('m-b', 'model_name_team-b_gpt', '{}', '{"team_id":"team-b"}', 'seed', 'seed');"#;

#[tokio::test]
async fn postgres_model_deletion_evicts_through_the_port() {
    let url = Environment::parse_from(["team-delete"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    let client = pool.get().await.unwrap();
    client.batch_execute(MODEL_SEED).await.unwrap();
    drop(client);
    let store = PostgresStore { pool: Some(pool) };
    let eviction = Recorder(Mutex::new(Vec::new()));
    let models = PostgresModelDeletion {
        store: &store,
        cache: None,
        lock: &ModelReconcileLock::default(),
        eviction: &eviction,
    };
    models
        .delete_team_models(&[String::from("team-a")])
        .await
        .unwrap();
    assert_eq!(
        *eviction.0.lock().unwrap(),
        ["catalog:{\"m-a\"}", "router:m-a"]
    );
    fixture.close_async().await.unwrap();
}

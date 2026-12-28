#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_context_sources::router_settings::MAX_ROUTER_SETTINGS_BYTES;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_base::auth_context::AuthContext;
use clap::Parser;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::app::spend::cli_writer_store;
use crate::routes::tests::{state_for, state_over};
use crate::state::ServerState;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;
use crate::state::shared::routed_stores;

const SEED_DUE_KEY_SQL: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "models", "auto_rotate", "rotation_interval", "rotation_count", "key_rotation_at") VALUES ('hash-due', ARRAY[]::TEXT[], true, '30d', 0, NULL)"#;
const AUDIT_ROWS_SQL: &str = r#"SELECT "action", "object_id" FROM "LiteLLM_AuditLog""#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[tokio::test]
async fn regenerate_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let composition = Slot::composed(&state.auth_key_lookup).expect("the slot composes");
    let shared = Arc::clone(&composition.invalidation);
    let shared_cache = Arc::clone(&composition.cache);
    let collabs = super::wiring::collaborators(&state, None);
    let invalidation = collabs
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
    let cache = collabs
        .cache
        .as_ref()
        .expect("the route reads the shared cache");
    assert!(Arc::ptr_eq(cache, &shared_cache));
}

fn admin_context() -> AuthContext {
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","auth_method":"api_key"}"#,
    )
    .unwrap();
    AuthContext { principal }
}

#[tokio::test]
async fn oversized_router_settings_are_rejected_before_decode() {
    let state = state_for(&shared_config());
    let oversized = format!(
        r#"{{"key":"sk-target","router_settings":{{"weights":{{"g":{{"d":1}}}},"pad":"{}"}}}}"#,
        "x".repeat(MAX_ROUTER_SETTINGS_BYTES)
    );
    let app = super::routes(&state)
        .layer(Extension(admin_context()))
        .layer(Extension(TaskTracker::new()));
    let request = Request::post("/key/regenerate")
        .header("content-type", "application/json")
        .body(Body::from(oversized))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        text.contains("router settings exceed one MiB"),
        "got {text}"
    );
}

#[test]
fn rotated_events_read_the_shared_audit_sink() {
    let state = state_for(&shared_config());
    let collabs = super::wiring::collaborators(&state, None);
    let parts = &state.audit_sink.parts;
    assert!(Arc::ptr_eq(&collabs.events.audit.settings, &parts.settings));
    assert!(Arc::ptr_eq(
        &collabs.events.audit.scheduler,
        &parts.scheduler
    ));
}

async fn database_state() -> (PostgresFixture, Arc<ServerState>, Arc<PostgresStore>) {
    let url = Environment::parse_from(["key-regenerate-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: secret-master-key\n  database_url: {}\nmodel_list:\n  - model_name: seeded-model\n    litellm_params: {{model: openai/seeded-model-upstream}}\nlitellm_settings:\n  store_audit_logs: true\n",
        fixture.options.url.expose_secret()
    ))
    .unwrap();
    let store = cli_writer_store(&state_for(&config)).expect("the writer store builds");
    let state = state_over(&config, Some(RoutedStores::writer_only(Arc::clone(&store))));
    (fixture, state, store)
}

#[tokio::test]
async fn scheduled_rotation_schedules_one_rotated_audit() {
    let (fixture, state, store) = database_state().await;
    let tasks = TaskTracker::new();
    let _parts = AuditSinkSlot::parts_with_tracker(&state, &tasks);
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let client = store.session().await.unwrap();
    client.batch_execute(SEED_DUE_KEY_SQL).await.unwrap();
    drop(client);
    let stores = RoutedStores::writer_only(Arc::clone(&store));
    super::scheduler::rotation_tick(&state, &stores, tasks.clone())
        .run()
        .await;
    tasks.close();
    tasks.wait().await;
    let reader = store.session().await.unwrap();
    let rows = reader.query(AUDIT_ROWS_SQL, &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, String>(0), "rotated");
    assert_eq!(rows[0].get::<_, String>(1), "hash-due");
    drop(reader);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn rotation_locks_with_the_shared_spend_lock() {
    let state = state_for(&shared_config());
    let stores = routed_stores(&state).expect("the writer store builds");
    let tick = super::scheduler::rotation_tick(&state, &stores, TaskTracker::new());
    assert!(addr_eq(
        tick.lock,
        Arc::as_ptr(&state.shared.model_sync.spend_lock)
    ));
}

#![cfg(test)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_server_base::registry_read_through::ResyncError;
use betterlite_server_base::registry_read_through::resyncs::{ModelKey, ModelSync as _};
use tokio::task::JoinSet;
use tokio::time::timeout;

use support::{Case, Harness, model_row, sealed, seed_model};

const MODELS_PARAMS: &str = r#"{"model":"gpt-4o-mini"}"#;

// _resync_model_deployments filters by model_name first, so an id match under another name waits for the id read
#[tokio::test]
async fn name_hit_adds_the_named_rows_only() {
    let case = Case::new().await;
    let store = case.store();
    seed_model(&store, "named-id", "gpt-test", MODELS_PARAMS).await;
    seed_model(&store, "gpt-test", "other-name", MODELS_PARAMS).await;
    let harness = Harness::new();
    harness.install_router();
    let read_through = harness.read_through(&store, Harness::db_objects(true));
    assert!(read_through.attempt("gpt-test").await);
    assert_eq!(harness.fakes.router.upserted_ids(), ["named-id"]);
    let journal = harness.journal.entries();
    let credentials = journal
        .iter()
        .position(|entry| entry == "credentials:start");
    let upsert = journal.iter().position(|entry| entry == "upsert:named-id");
    let ordered = matches!(
        (credentials, upsert),
        (Some(credential_position), Some(upsert_position)) if credential_position < upsert_position
    );
    assert!(ordered, "the credential sync precedes the add");
    case.close().await;
}

// find_many returns every deployment of the model group, and _add_deployment adds them all
#[tokio::test]
async fn a_name_hit_adds_every_row_of_the_group() {
    let case = Case::new().await;
    let store = case.store();
    seed_model(&store, "first-id", "gpt-test", MODELS_PARAMS).await;
    seed_model(&store, "second-id", "gpt-test", MODELS_PARAMS).await;
    let harness = Harness::new();
    harness.install_router();
    let read_through = harness.read_through(&store, Harness::db_objects(true));
    assert!(read_through.attempt("gpt-test").await);
    let mut ids = harness.fakes.router.upserted_ids();
    ids.sort();
    assert_eq!(ids, ["first-id", "second-id"]);
    case.close().await;
}

#[tokio::test]
async fn id_hit_after_a_name_miss_adds_the_row() {
    let case = Case::new().await;
    let store = case.store();
    seed_model(&store, "gpt-test", "other-name", MODELS_PARAMS).await;
    let harness = Harness::new();
    harness.install_router();
    let read_through = harness.read_through(&store, Harness::db_objects(true));
    assert!(read_through.attempt("gpt-test").await);
    assert_eq!(harness.fakes.router.upserted_ids(), ["gpt-test"]);
    case.close().await;
}

#[tokio::test]
async fn no_rows_answers_false_and_adds_nothing() {
    let case = Case::new().await;
    let store = case.store();
    let harness = Harness::new();
    harness.install_router();
    let read_through = harness.read_through(&store, Harness::db_objects(true));
    assert!(!read_through.attempt("missing-model").await);
    assert!(harness.fakes.router.upserts().is_empty());
    assert!(harness.journal.entries().is_empty());
    case.close().await;
}

// no router: add_deployment rebuilds it, and the answer is whether the handle names one afterwards
#[tokio::test]
async fn no_router_add_deployment_answers_a_router_exists() {
    let case = Case::new().await;
    let store = case.store();
    seed_model(&store, "db-id", "gpt-test", MODELS_PARAMS).await;
    let harness = Harness::with_master_key();
    harness.fakes.router.set_exists(false);
    harness.fakes.router.install_build();
    harness.fakes.rows.set(vec![model_row("db-id")]);
    let read_through = harness.read_through(&store, Harness::db_objects(true));
    assert!(read_through.attempt("gpt-test").await);
    assert!(harness.handle.get().is_some());
    assert_eq!(harness.fakes.router.builds(), 1);
    case.close().await;
}

#[tokio::test]
async fn no_router_without_a_rebuild_answers_false() {
    let case = Case::new().await;
    let store = case.store();
    seed_model(&store, "db-id", "gpt-test", MODELS_PARAMS).await;
    let harness = Harness::new();
    harness.fakes.router.set_exists(false);
    let read_through = harness.read_through(&store, Harness::db_objects(true));
    assert!(!read_through.attempt("gpt-test").await);
    assert!(harness.handle.get().is_none());
    assert_eq!(harness.fakes.router.builds(), 0);
    case.close().await;
}

// the credential sync of one holder runs inside the reconcile lock, so the other cannot add its rows first
#[tokio::test]
async fn a_second_holder_waits_while_credentials_and_rows_are_added() {
    let case = Case::new().await;
    let store = case.store();
    seed_model(&store, "alpha-id", "alpha", MODELS_PARAMS).await;
    seed_model(&store, "beta-id", "beta", MODELS_PARAMS).await;
    let harness = Harness::new();
    harness.install_router();
    harness.fakes.credentials.hold_first();
    let first = harness.read_through(&store, Harness::db_objects(true));
    let second = harness.read_through(&store, Harness::db_objects(true));
    let mut tasks = JoinSet::new();
    let _first = tasks.spawn(async move { first.attempt("alpha").await });
    timeout(
        Duration::from_secs(5),
        harness.fakes.credentials.started().notified(),
    )
    .await
    .expect("the first holder reached the credential sync");
    let _second = tasks.spawn(async move { second.attempt("beta").await });
    harness.fakes.credentials.release();
    assert!(tasks.join_next().await.unwrap().unwrap());
    assert!(tasks.join_next().await.unwrap().unwrap());
    assert_eq!(
        harness.journal.entries(),
        [
            "credentials:start",
            "credentials:end",
            "config",
            "upsert:alpha-id",
            "credentials:start",
            "credentials:end",
            "config",
            "upsert:beta-id",
        ]
    );
    case.close().await;
}

#[tokio::test]
async fn disabled_proxy_db_objects_reads_no_rows() {
    let case = Case::new().await;
    let store = case.store();
    seed_model(&store, "disabled-id", "gpt-test", MODELS_PARAMS).await;
    let harness = Harness::new();
    harness.install_router();
    let read_through = harness.read_through(&store, Harness::db_objects(false));
    assert!(!read_through.attempt("gpt-test").await);
    assert!(harness.fakes.router.upserts().is_empty());
    assert!(harness.journal.entries().is_empty());
    case.close().await;
}

// find_rows hands the row on as stored, and add_rows is where B8382 decrypts the one param
#[tokio::test]
async fn find_rows_keeps_an_encrypted_value_sealed_until_add_rows_decrypts_it() {
    let case = Case::new().await;
    let store = case.store();
    let sealed_key = sealed("sk-secret");
    let params = format!(r#"{{"model":"gpt-4o-mini","api_key":"{sealed_key}"}}"#);
    seed_model(&store, "sealed-id", "gpt-test", &params).await;
    let harness = Harness::new();
    harness.install_router();
    let sync = harness.model_sync(&store);
    let rows = sync.find_rows(ModelKey::Name("gpt-test")).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].fields.litellm_params.0.get("api_key"),
        Some(&JsonData::String(sealed_key))
    );
    let read_through = harness.read_through(&store, Harness::db_objects(true));
    assert!(read_through.attempt("gpt-test").await);
    let upserts = harness.fakes.router.upserts();
    let Some(Json::Object(upsert_params)) = upserts[0].get("litellm_params") else {
        panic!("the deployment carries litellm_params");
    };
    assert_eq!(
        upsert_params.get("api_key"),
        Some(&Json::Text(String::from("sk-secret")))
    );
    case.close().await;
}

#[tokio::test]
async fn a_database_error_becomes_a_resync_error() {
    let dead = Arc::new(PostgresStore { pool: None });
    let harness = Harness::new();
    let sync = harness.model_sync(&dead);
    let outcome = sync.find_rows(ModelKey::Id("gpt-test")).await;
    let Err(ResyncError::Failed { message }) = outcome else {
        panic!("a database error is a ResyncError::Failed");
    };
    assert!(!message.is_empty());
    let read_through = harness.read_through(&dead, Harness::db_objects(true));
    assert!(!read_through.attempt("gpt-test").await);
    assert!(harness.journal.entries().is_empty());
}

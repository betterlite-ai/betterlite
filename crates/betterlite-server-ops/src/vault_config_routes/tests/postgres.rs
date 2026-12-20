#![cfg(test)]

use super::super::{PATH, PROBE_PATH, router, store::VaultStore as _};
use super::fixtures::{Fixture, request};
use axum::Router;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::{
    database_replica::availability::Availability, postgres_store::session::PostgresStore,
};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_management::config_override_support::persist::DatabaseConfigOverrideStore;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;
use tokio_postgres::NoTls;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}
const SCHEMA: &str = "CREATE TABLE \"LiteLLM_ConfigOverrides\" (config_type TEXT PRIMARY KEY, config_value JSONB, updated_at TIMESTAMP NOT NULL)";

async fn database() -> (PostgresFixture, Pool, Arc<DatabaseConfigOverrideStore>) {
    let url = Environment::parse_from(["vault-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    let store = Arc::new(DatabaseConfigOverrideStore {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
        availability: Availability::default(),
    });
    (fixture, pool, store)
}

#[tokio::test]
async fn postgres_initialization_rolls_back() {
    let (database, pool, store) = database().await;
    let mut fixture = Fixture::new();
    fixture.state.database = Some(store);
    fixture.seed_environment();
    {
        let mut runtime = fixture.state.runtime.lock().unwrap();
        runtime.environment.boot.insert(
            "HCP_VAULT_REFRESH_INTERVAL".to_owned(),
            "invalid".to_owned(),
        );
        drop(runtime);
    };
    let previous = fixture.values();
    let (status, error) = request(
        &router(fixture.state.clone()),
        "POST",
        PATH,
        r#"{"vault_addr":"https://new","vault_token":"new-secret"}"#,
    )
    .await;
    assert_eq!(status, 500);
    assert!(!error.to_string().contains("secret initialization detail"));
    assert_eq!(fixture.values(), previous);
    assert_unpublished(&fixture);
    let client = pool.get().await.unwrap();
    assert!(
        client
            .query("SELECT * FROM \"LiteLLM_ConfigOverrides\"", &[])
            .await
            .unwrap()
            .is_empty()
    );
    drop(client);
    pool.close();
    database.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_persistence_failure_keeps_runtime() {
    let (database, pool, store) = database().await;
    let mut fixture = Fixture::new();
    fixture.state.database = Some(Arc::<DatabaseConfigOverrideStore>::clone(&store));
    let client = pool.get().await.unwrap();
    client.batch_execute("ALTER TABLE \"LiteLLM_ConfigOverrides\" ADD CONSTRAINT reject_insert CHECK (config_type <> 'hashicorp_vault')").await.unwrap();
    drop(client);
    let app = router(fixture.state.clone());
    assert_eq!(
        request(
            &app,
            "POST",
            PATH,
            r#"{"vault_addr":"https://new","vault_token":"new-secret"}"#
        )
        .await
        .0,
        500
    );
    assert_eq!(fixture.values()["HCP_VAULT_TOKEN"], "new-secret");
    assert_eq!(request(&app, "POST", PROBE_PATH, "").await.0, 200);
    assert!(store.read().await.unwrap().is_none());
    assert_unpublished(&fixture);
    pool.close();
    database.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_crud_and_delete_failure() {
    let (database, pool, store) = database().await;
    let mut fixture = Fixture::new();
    fixture.state.database = Some(Arc::<DatabaseConfigOverrideStore>::clone(&store));
    assert_null_rows(&pool, &store).await;
    let app = router(fixture.state.clone());
    assert_eq!(
        request(
            &app,
            "POST",
            PATH,
            r#"{"vault_addr":"https://new","vault_token":"new-secret"}"#
        )
        .await
        .0,
        200
    );
    let stored = store.read().await.unwrap().unwrap();
    assert!(!stored.to_string().contains("new-secret"));
    assert_eq!(
        request(&app, "GET", PATH, "").await.1["values"]["vault_addr"],
        "https://new"
    );
    assert_delete_failure(&pool, &app, &fixture).await;
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    assert!(store.read().await.unwrap().is_none());
    {
        let audits = fixture.audit.0.lock().unwrap();
        let before = audits[1].before_value.as_ref().unwrap().to_string();
        assert!(before.contains("vault_token"));
        assert_eq!(audits.len(), 2);
        drop(audits);
    };
    pool.close();
    database.close_async().await.unwrap();
}

async fn assert_null_rows(pool: &Pool, store: &DatabaseConfigOverrideStore) {
    let seed = pool.get().await.unwrap();
    seed.batch_execute(
        "INSERT INTO \"LiteLLM_ConfigOverrides\" VALUES ('hashicorp_vault', 'null', now())",
    )
    .await
    .unwrap();
    drop(seed);
    assert_eq!(store.read().await.unwrap(), Some(JsonValue::Null));
    let update = pool.get().await.unwrap();
    update
        .batch_execute("UPDATE \"LiteLLM_ConfigOverrides\" SET config_value = NULL")
        .await
        .unwrap();
    drop(update);
    assert_eq!(store.read().await.unwrap(), Some(JsonValue::Null));
}

async fn assert_delete_failure(pool: &Pool, app: &Router, fixture: &Fixture) {
    let client = pool.get().await.unwrap();
    client.batch_execute("CREATE FUNCTION reject_delete() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''denied''; END'; CREATE TRIGGER reject_delete BEFORE DELETE ON \"LiteLLM_ConfigOverrides\" FOR EACH ROW EXECUTE FUNCTION reject_delete()").await.unwrap();
    let (status, error) = request(app, "DELETE", PATH, "").await;
    assert_eq!(status, 500);
    assert_eq!(error["error"]["type"], "internal_server_error");
    assert_eq!(error["error"]["message"], "Internal server error");
    assert_eq!(fixture.values()["HCP_VAULT_TOKEN"], "new-secret");
    assert_eq!(fixture.audit.0.lock().unwrap().len(), 1);
    client
        .batch_execute("DROP TRIGGER reject_delete ON \"LiteLLM_ConfigOverrides\"")
        .await
        .unwrap();
    drop(client);
}

fn assert_unpublished(fixture: &Fixture) {
    let runtime = fixture.state.runtime.lock().unwrap();
    assert!(runtime.marker.vault_last_config.is_none());
    drop(runtime);
    assert!(fixture.audit.0.lock().unwrap().is_empty());
}

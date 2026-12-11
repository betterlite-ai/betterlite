#![cfg(test)]

use super::super::{PATH, router, store::CyberArkStore as _};
use super::fixtures::{Fixture, request};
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
async fn database() -> (PostgresFixture, Pool, Arc<DatabaseConfigOverrideStore>) {
    let url = Environment::parse_from(["cyberark-tests"])
        .url
        .map(SecretString::from);
    let database = PostgresFixture::provision_with_statements(url.as_ref(), vec!["CREATE TABLE \"LiteLLM_ConfigOverrides\" (config_type TEXT PRIMARY KEY, config_value JSONB, updated_at TIMESTAMP NOT NULL)".to_owned()]).resolve().await.unwrap();
    let manager = Manager::new(database.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    let store = Arc::new(DatabaseConfigOverrideStore {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
        availability: Availability::default(),
    });
    (database, pool, store)
}

#[tokio::test]
async fn postgres_encryption_null_and_delete() {
    let (database, pool, store) = database().await;
    assert!(store.fetch().await.unwrap().is_none());
    assert!(!store.remove().await.unwrap());
    let client = pool.get().await.unwrap();
    client
        .batch_execute("INSERT INTO \"LiteLLM_ConfigOverrides\" VALUES ('cyberark', NULL, now())")
        .await
        .unwrap();
    assert_eq!(store.fetch().await.unwrap(), Some(JsonValue::Null));
    client
        .batch_execute("UPDATE \"LiteLLM_ConfigOverrides\" SET config_value = 'null'")
        .await
        .unwrap();
    assert_eq!(store.fetch().await.unwrap(), Some(JsonValue::Null));
    drop(client);
    let mut fixture = Fixture::new();
    fixture.state.database = Some(Arc::<DatabaseConfigOverrideStore>::clone(&store));
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "POST", PATH, "{}").await.0, 200);
    let stored = store.fetch().await.unwrap().unwrap();
    assert!(!stored.to_string().contains("boot-secret"));
    assert!(!stored.to_string().contains("https://conjur"));
    assert_eq!(
        request(&app, "GET", PATH, "").await.1["values"]["cyberark_account"],
        "boot-account"
    );
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    assert!(store.fetch().await.unwrap().is_none());
    assert_eq!(fixture.audit.0.lock().unwrap().len(), 2);
    pool.close();
    database.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_write_failure_rolls_back() {
    let (database, pool, store) = database().await;
    let mut fixture = Fixture::new();
    fixture.state.database = Some(Arc::<DatabaseConfigOverrideStore>::clone(&store));
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "POST", PATH, "{}").await.0, 200);
    let before = store.fetch().await.unwrap();
    let client = pool.get().await.unwrap();
    client.batch_execute("CREATE FUNCTION reject_update() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''private-secret''; END'; CREATE TRIGGER reject_update BEFORE UPDATE ON \"LiteLLM_ConfigOverrides\" FOR EACH ROW EXECUTE FUNCTION reject_update()").await.unwrap();
    drop(client);
    let (status, reply) = request(
        &app,
        "POST",
        PATH,
        r#"{"cyberark_api_base":"https://edited","cyberark_api_key":"edited-secret"}"#,
    )
    .await;
    assert_eq!(status, 500);
    assert!(!reply.to_string().contains("private-secret"));
    assert_eq!(store.fetch().await.unwrap(), before);
    assert_eq!(fixture.values()["CYBERARK_API_BASE"], "https://conjur");
    assert_eq!(fixture.audit.0.lock().unwrap().len(), 1);
    pool.close();
    database.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_read_and_delete_errors_preserve_runtime() {
    let (database, pool, store) = database().await;
    let mut fixture = Fixture::new();
    fixture.state.database = Some(store);
    let app = router(fixture.state.clone());
    assert_eq!(
        request(
            &app,
            "POST",
            PATH,
            r#"{"cyberark_api_key":"edited-secret"}"#
        )
        .await
        .0,
        200
    );
    let client = pool.get().await.unwrap();
    client.batch_execute("CREATE FUNCTION reject_delete() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''private-secret''; END'; CREATE TRIGGER reject_delete BEFORE DELETE ON \"LiteLLM_ConfigOverrides\" FOR EACH ROW EXECUTE FUNCTION reject_delete()").await.unwrap();
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 500);
    assert_eq!(fixture.values()["CYBERARK_API_KEY"], "edited-secret");
    assert_eq!(fixture.audit.0.lock().unwrap().len(), 1);
    client
        .batch_execute("DROP TABLE \"LiteLLM_ConfigOverrides\"")
        .await
        .unwrap();
    drop(client);
    let (status, reply) = request(&app, "GET", PATH, "").await;
    assert_eq!(status, 500);
    assert_eq!(reply["error"]["type"], "internal_server_error");
    pool.close();
    database.close_async().await.unwrap();
}

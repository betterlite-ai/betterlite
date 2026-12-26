#![cfg(test)]

use std::sync::Arc;

use crate::password_login::ports::LoginRows as _;
use crate::password_login::postgres::PostgresLoginRows;
use betterlite_config::loader::startup::process_environment;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, Utc};
use deadpool_postgres::{Manager, Pool, Runtime};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

#[tokio::test]
async fn case_insensitive_lookup_and_password_writes() {
    let url = process_environment()
        .remove("POSTGRES_TEST_URL")
        .map(SecretString::from)
        .unwrap();
    let fixture = PostgresFixture::provision_with_statements(Some(&url), vec![r#"CREATE TABLE "LiteLLM_UserTable" (user_id text PRIMARY KEY, user_email text, password text, password_reset_required boolean, last_breach_check_at timestamp)"#.to_owned()]).resolve().await.unwrap();
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .max_size(2)
        .runtime(Runtime::Tokio1)
        .build()
        .unwrap();
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    }));
    let client = pool.get().await.unwrap();
    client.execute(r#"INSERT INTO "LiteLLM_UserTable" VALUES ('alice', 'Alice@Example.com', 'legacy', true, NULL), ('other', 'other@example.com', 'other', false, NULL)"#, &[]).await.unwrap();
    let rows = PostgresLoginRows { stores: &stores };
    check_password_writes(&rows).await;
    drop(client);
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn check_password_writes(rows: &PostgresLoginRows<'_>) {
    let user = rows.find_email("ALICE@example.COM").await.unwrap().unwrap();
    assert_eq!(user.user_id, "alice");
    assert!(rows.find_email("unknown").await.unwrap().is_none());
    rows.rehash("alice", &SecretString::from("scrypt:replacement"))
        .await
        .unwrap();
    rows.stamp("alice", DateTime::<Utc>::UNIX_EPOCH, false)
        .await
        .unwrap();
    rows.stamp("other", DateTime::<Utc>::UNIX_EPOCH, true)
        .await
        .unwrap();
    let updated = rows.find_email("alice@example.com").await.unwrap().unwrap();
    assert_eq!(
        updated.password.unwrap().expose_secret(),
        "scrypt:replacement"
    );
    assert!(updated.password_reset_required.unwrap().0);
    assert_eq!(
        updated.last_breach_check_at.unwrap().utc(),
        DateTime::<Utc>::UNIX_EPOCH
    );
    let other = rows.find_email("other@example.com").await.unwrap().unwrap();
    assert_eq!(other.password.unwrap().expose_secret(), "other");
    assert!(other.password_reset_required.unwrap().0);
}

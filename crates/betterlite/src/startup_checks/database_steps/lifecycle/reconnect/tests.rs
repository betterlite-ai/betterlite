use std::sync::Arc;

use betterlite_db::db_lifecycle::read_only::ReconnectControl;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;

use super::PostgresReconnect;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn configured_url() -> Option<SecretString> {
    Environment::parse_from(["reconnect-tests"])
        .url
        .map(SecretString::from)
}

#[tokio::test]
async fn reconnect_and_force_recreate_succeed_with_a_writable_database() {
    let configured = configured_url();
    let mut provision = PostgresFixture::provision_with_statements(configured.as_ref(), Vec::new());
    let fixture = provision.resolve().await.unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let reconnect = PostgresReconnect {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
    };

    assert!(reconnect.reconnect("probe", None).await);
    assert!(reconnect.force_recreate("probe", None).await);

    drop(reconnect);
    pool.close();
    yield_now().await;
    fixture.close_async().await.unwrap();
}

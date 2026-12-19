use std::sync::Arc;

use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::coordination_redis_routes::database::{
    DatabaseGeneralSettings, GeneralSettingsRows as _,
};
use crate::coordination_redis_routes::settings::SettingsFailure;

use super::support::json;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Fixture {
    fixture: PostgresFixture,
    pool: Pool,
}

impl Fixture {
    async fn start() -> Self {
        let configured = Environment::parse_from(["coordination-redis-route-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the catalogs are UTF-8");
        let fixture = PostgresFixture::provision_with_statements(configured.as_ref(), statements)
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
        Self { fixture, pool }
    }

    fn rows(&self) -> DatabaseGeneralSettings {
        DatabaseGeneralSettings {
            store: Arc::new(PostgresStore {
                pool: Some(self.pool.clone()),
            }),
            availability: Availability::default(),
        }
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture database drops");
    }
}

#[tokio::test]
async fn the_general_settings_row_round_trips_through_the_database() {
    let fixture = Fixture::start().await;
    let rows = fixture.rows();
    assert!(rows.read().await.expect("the first read runs").is_none());
    let row = json!({
        "log": "error",
        "coordination_redis": {"host": "redis-a", "port": 6379}
    });
    rows.write(&row).await.expect("the row writes");
    assert_eq!(rows.read().await.expect("the row reads back").unwrap(), row);
    fixture.close().await;
}

#[tokio::test]
async fn a_second_write_replaces_the_coordination_redis_block() {
    let fixture = Fixture::start().await;
    let rows = fixture.rows();
    rows.write(&json!({"coordination_redis": {"host": "redis-a"}}))
        .await
        .expect("the first row writes");
    let updated = json!({"coordination_redis": {"host": "redis-b"}});
    rows.write(&updated).await.expect("the second row writes");
    let stored = rows.read().await.expect("the row reads back").unwrap();
    assert_eq!(stored, updated);
    fixture.close().await;
}

#[tokio::test]
async fn a_non_object_config_value_is_reported_as_not_an_object() {
    let fixture = Fixture::start().await;
    let client = fixture.pool.get().await.expect("a fixture connection");
    // LiteLLM re-decodes a stored JSON string too, so a number is the row that reaches this check.
    client
        .execute(
            "INSERT INTO \"LiteLLM_Config\" (\"param_name\", \"param_value\") VALUES ($1, $2::text::jsonb)",
            &[&"general_settings", &"42"],
        )
        .await
        .expect("the config row commits");
    let rows = fixture.rows();
    let failure = rows.read().await.expect_err("a string row is not settings");
    assert_eq!(failure, SettingsFailure::NotAnObject);
    fixture.close().await;
}

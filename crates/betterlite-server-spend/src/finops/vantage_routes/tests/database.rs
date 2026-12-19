#![cfg(test)]

use std::sync::Arc;

use betterlite_db::database_replica::availability::Availability;
use betterlite_db::finops::vantage_settings::VantageSettingsWrite;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use betterlite_secrets::secret_codec::Algorithm;
use betterlite_secrets::secret_codec::CipherSettings;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use tokio::task::yield_now;
use tokio_postgres::NoTls;

use super::store::DatabaseVantageSettings;
use super::store::VantageSettingsStore as _;

const POOL_SIZE: usize = 2;
const NULL_INSERT: &str =
    r#"INSERT INTO "LiteLLM_Config" ("param_name", "param_value") VALUES ($1, NULL)"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Database {
    async fn provision() -> Self {
        let url = Environment::parse_from(["vantage-routes-tests"])
            .url
            .map(SecretString::from);
        let fixture =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![BASELINE.to_owned()])
                .resolve()
                .await
                .expect("a provisioned database");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("a database config");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(POOL_SIZE)
            .build()
            .expect("a connection pool");
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    async fn close(self) {
        self.store.pool.as_ref().expect("a pool").close();
        yield_now().await;
        self.fixture.close_async().await.expect("a closed fixture");
    }
}

fn cipher_settings() -> CipherSettings {
    CipherSettings {
        signing_key: Some(SecretString::from(
            "a sufficiently long vantage routes test salt".to_owned(),
        )),
        algorithm: Algorithm::XSalsa20Poly1305,
    }
}

fn write() -> VantageSettingsWrite {
    VantageSettingsWrite {
        api_key: SecretString::from("key-123456789".to_owned()),
        integration_token: SecretString::from("token-123456789".to_owned()),
        base_url: "https://api.vantage.sh".to_owned(),
    }
}

#[tokio::test]
async fn database_adapter_round_trips_and_deletes_settings() {
    let database = Database::provision().await;
    let adapter = DatabaseVantageSettings::new(
        Arc::clone(&database.store),
        Availability::default(),
        cipher_settings(),
    );
    assert!(adapter.load().await.expect("a settings read").is_none());
    adapter.save(&write()).await.expect("a settings write");
    let loaded = adapter
        .load()
        .await
        .expect("a settings read")
        .expect("the stored settings");
    assert_eq!(
        loaded.api_key.expect("an api key").expose_secret(),
        "key-123456789"
    );
    assert_eq!(
        loaded
            .integration_token
            .expect("an integration token")
            .expose_secret(),
        "token-123456789"
    );
    assert_eq!(loaded.base_url.as_deref(), Some("https://api.vantage.sh"));
    assert!(adapter.delete().await.expect("a delete"));
    assert!(!adapter.delete().await.expect("a second delete"));
    database.close().await;
}

#[tokio::test]
async fn database_adapter_delete_counts_a_null_row() {
    let database = Database::provision().await;
    let session = database.store.session().await.expect("a session");
    session
        .execute(NULL_INSERT, &[&"vantage_settings"])
        .await
        .expect("a null row");
    let adapter = DatabaseVantageSettings::new(
        Arc::clone(&database.store),
        Availability::default(),
        cipher_settings(),
    );
    assert!(adapter.delete().await.expect("a delete"));
    database.close().await;
}

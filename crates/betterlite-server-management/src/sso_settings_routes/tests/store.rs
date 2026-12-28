#![cfg_attr(
    test,
    expect(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "the fixtures write LiteLLM JSON with json! and compare serde_json values"
    )
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::SSO_CONFIG_ROW_ID;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use tokio_postgres::NoTls;

use super::super::state::{
    ConfigParamInvalidator, EnvironmentInvalidationError, EnvironmentVariablesStore as _,
    SsoSettingsWriter as _,
};
use super::super::store::{DatabaseEnvironmentVariables, DatabaseSsoSettingsWriter};

const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_SSOConfig" (
    id TEXT PRIMARY KEY,
    sso_settings JSONB,
    updated_at TIMESTAMP
);
CREATE TABLE "LiteLLM_Config" (
    param_name TEXT PRIMARY KEY,
    param_value JSONB
);
"#;

const SSO_ROW_SQL: &str = r#"SELECT sso_settings::text FROM "LiteLLM_SSOConfig" WHERE id = $1"#;
const SEED_CONFIG_SQL: &str =
    r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES ($1, $2::text::JSONB)"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct TestDatabase {
    fixture: PostgresFixture,
    pool: Pool,
    store: Arc<PostgresStore>,
    availability: Arc<Availability>,
}

impl TestDatabase {
    async fn start() -> Self {
        let url = Environment::parse_from(["b1661-sso-settings-tests"])
            .url
            .map(SecretString::from);
        let fixture =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
                .resolve()
                .await
                .unwrap();
        let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(4).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore {
                pool: Some(pool.clone()),
            }),
            pool,
            availability: Arc::new(Availability::default()),
        }
    }

    async fn sso_settings(&self) -> Option<JsonValue> {
        let client = self.pool.get().await.unwrap();
        let row = client
            .query_opt(SSO_ROW_SQL, &[&SSO_CONFIG_ROW_ID])
            .await
            .unwrap()?;
        let text: Option<String> = row.get(0);
        Some(serde_json::from_str(text.as_deref()?).unwrap())
    }

    async fn seed_config(&self, text: &str) {
        let client = self.pool.get().await.unwrap();
        client
            .execute(SEED_CONFIG_SQL, &[&"environment_variables", &text])
            .await
            .unwrap();
    }

    async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

#[derive(Default)]
struct RecordingInvalidator {
    names: Mutex<Vec<String>>,
}

#[async_trait]
impl ConfigParamInvalidator for RecordingInvalidator {
    async fn invalidate(&self, param_name: &str) -> Result<(), EnvironmentInvalidationError> {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(param_name.to_owned());
        Ok(())
    }
}

#[tokio::test]
async fn sso_settings_writer_upserts_and_replaces_the_sso_row() {
    let database = TestDatabase::start().await;
    let writer = DatabaseSsoSettingsWriter {
        store: Arc::clone(&database.store),
    };

    writer
        .upsert_sso_settings(r#"{"google_client_id":"first"}"#)
        .await
        .unwrap();
    assert_eq!(
        database.sso_settings().await,
        Some(json!({"google_client_id": "first"}))
    );

    writer
        .upsert_sso_settings(r#"{"google_client_id":"second"}"#)
        .await
        .unwrap();
    assert_eq!(
        database.sso_settings().await,
        Some(json!({"google_client_id": "second"}))
    );
    database.close().await;
}

#[tokio::test]
async fn database_environment_variables_reads_and_writes_the_config_row() {
    let database = TestDatabase::start().await;
    let variables = DatabaseEnvironmentVariables {
        stores: RoutedStores {
            writer: Arc::clone(&database.store),
            reader: Arc::clone(&database.store),
            availability: Arc::clone(&database.availability),
        },
        invalidator: Arc::new(RecordingInvalidator::default()),
    };

    assert_eq!(variables.environment_variables().await.unwrap(), None);

    database
        .seed_config(r#"{"GOOGLE_CLIENT_ID":"old","CUSTOM_FLAG":"keep"}"#)
        .await;
    let stored = variables.environment_variables().await.unwrap();
    let Some(JsonData::Object(entries)) = stored else {
        panic!("the seeded environment_variables row reads as an object");
    };
    assert_eq!(
        entries.get("GOOGLE_CLIENT_ID"),
        Some(&JsonData::String(String::from("old")))
    );

    let mut cleared = BTreeMap::new();
    cleared.insert(
        "CUSTOM_FLAG".to_owned(),
        JsonData::String(String::from("keep")),
    );
    variables
        .update_environment_variables(&cleared)
        .await
        .unwrap();
    assert_eq!(
        variables.environment_variables().await.unwrap(),
        Some(JsonData::Object(cleared))
    );
    database.close().await;
}

#[tokio::test]
async fn database_environment_variables_invalidates_the_config_row() {
    let database = TestDatabase::start().await;
    let invalidator = Arc::new(RecordingInvalidator::default());
    let handle = Arc::clone(&invalidator);
    let variables = DatabaseEnvironmentVariables {
        stores: RoutedStores {
            writer: Arc::clone(&database.store),
            reader: Arc::clone(&database.store),
            availability: Arc::clone(&database.availability),
        },
        invalidator: handle,
    };

    variables.invalidate_environment().await.unwrap();
    let names = invalidator
        .names
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(names, vec![String::from("environment_variables")]);
    database.close().await;
}

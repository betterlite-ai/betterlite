#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::combined_key_read::error::KeyReadError;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::{DatabaseResolver, key_from_row};
use crate::auth::master_database_auth::resolver_for;
use crate::routes::tests::{empty_config, state_for};

const SCHEMA: &str = r#"
ALTER TABLE "LiteLLM_VerificationToken"
    ADD COLUMN IF NOT EXISTS project_id TEXT,
    ADD COLUMN IF NOT EXISTS total_spend DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    ADD COLUMN IF NOT EXISTS tpd_limit BIGINT,
    ADD COLUMN IF NOT EXISTS object_permission_id TEXT,
    ADD COLUMN IF NOT EXISTS settings_updated_at TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS last_active TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS key_type TEXT,
    ADD COLUMN IF NOT EXISTS budget_fallbacks JSONB NOT NULL DEFAULT '{}'::jsonb,
    ADD COLUMN IF NOT EXISTS router_settings JSONB,
    ADD COLUMN IF NOT EXISTS budget_limits JSONB;
ALTER TABLE "LiteLLM_TeamTable"
    ADD COLUMN IF NOT EXISTS soft_budget DOUBLE PRECISION,
    ADD COLUMN IF NOT EXISTS tpd_limit BIGINT,
    ADD COLUMN IF NOT EXISTS object_permission_id TEXT;
ALTER TABLE "LiteLLM_BudgetTable"
    ADD COLUMN IF NOT EXISTS tpd_limit BIGINT;
CREATE TABLE IF NOT EXISTS "LiteLLM_ProjectTable" (
    "project_id" TEXT NOT NULL,
    "project_alias" TEXT,
    "metadata" JSONB NOT NULL DEFAULT '{}',
    "created_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "created_by" TEXT NOT NULL,
    "updated_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "updated_by" TEXT NOT NULL,
    CONSTRAINT "LiteLLM_ProjectTable_pkey" PRIMARY KEY ("project_id")
);
"#;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn config_with_database() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  database_url: postgresql://user:pass@localhost:5432/betterlite\n")
    .expect("the test config loads")
}

async fn database_with(statements: Vec<String>) -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["master-database-auth-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("the fixture provisions");
    let config = fixture
        .options
        .url
        .expose_secret()
        .parse()
        .expect("the test database URL parses");
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .expect("the test pool builds");
    (fixture, pool)
}

async fn database() -> (PostgresFixture, Pool) {
    database_with(vec![BASELINE.to_owned(), SCHEMA.to_owned()]).await
}

#[test]
fn key_from_row_constructs_the_key() {
    let row = r#"{"token":"hash-1","user_id":"alice","key_alias":"alice-key","spend":1.25,"litellm_budget_table_max_budget":25.5}"#;
    let key = key_from_row(row).expect("the row decodes");
    let identity = key_identity(&key);
    assert_eq!(identity.user_id.as_deref(), Some("alice"));
    assert!(identity.user_role.is_none());
    let value = serde_json::to_value(&key).expect("the key serializes");
    assert_eq!(value["token"].as_str(), Some("hash-1"));
    assert_eq!(value["max_budget"].as_f64(), Some(25.5));
}

#[test]
fn invalid_row_json_is_a_json_error() {
    let error = key_from_row("not json").expect_err("the row does not decode");
    assert!(matches!(error, KeyLookupError::Json(_)));
}

#[test]
fn a_token_that_is_not_a_string_is_a_view_error() {
    let error = key_from_row(r#"{"token":5}"#).expect_err("the token is not a string");
    assert!(matches!(error, KeyLookupError::Read(KeyReadError::View(_))));
}

#[test]
fn for_state_builds_only_with_a_database() {
    let configured = state_for(&config_with_database());
    assert!(DatabaseResolver::for_state(&configured).is_some());
    let bare = state_for(&empty_config());
    assert!(DatabaseResolver::for_state(&bare).is_none());
}

#[test]
fn resolver_for_falls_back_to_the_database() {
    let state = state_for(&config_with_database());
    assert!(resolver_for(&state).is_some());
}

#[tokio::test]
async fn missing_pool_surfaces_a_connect_failure() {
    let resolver = DatabaseResolver {
        store: Arc::new(PostgresStore { pool: None }),
    };
    let failure = resolver
        .resolve("hash-1")
        .await
        .expect_err("the store has no pool");
    assert!(matches!(
        failure,
        AuthFailure::Database(fault) if fault.error_type == ErrorType::Connect
    ));
}

#[tokio::test]
async fn a_failed_query_is_a_driver_failure() {
    let (fixture, pool) = database_with(vec![BASELINE.to_owned()]).await;
    let resolver = DatabaseResolver {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
    };
    let failure = resolver
        .resolve(&hash_token("sk-alice-token"))
        .await
        .expect_err("the combined query fails without its columns");
    assert!(matches!(
        failure,
        AuthFailure::Database(fault) if fault.error_type == ErrorType::RawQuery
    ));
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn resolves_a_seeded_key_from_the_database() {
    let (fixture, pool) = database().await;
    let hash = hash_token("sk-alice-token");
    let client = pool.get().await.expect("the test pool connects");
    client
        .execute(
            r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id, models) VALUES ($1, 'alice', ARRAY[]::TEXT[])"#,
            &[&hash],
        )
        .await
        .expect("the key row inserts");
    drop(client);
    let resolver = DatabaseResolver {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
    };
    let key = resolver
        .resolve(&hash)
        .await
        .expect("the seeded key resolves");
    let identity = key_identity(&key);
    assert_eq!(identity.user_id.as_deref(), Some("alice"));
    let value = serde_json::to_value(&key).expect("the key serializes");
    assert_eq!(value["token"].as_str(), Some(hash.as_str()));
    let absent = resolver
        .resolve(&hash_token("sk-other"))
        .await
        .expect_err("the key is absent");
    assert!(matches!(
        absent,
        AuthFailure::Proxy { exception, .. }
            if exception.code == "401" && exception.param.as_deref() == Some("key")
    ));
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

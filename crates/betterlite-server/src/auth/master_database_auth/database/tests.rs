#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_lookup::cache::{KeyCache as _, KeyCacheWriter as _};
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::combined_key_read::error::{DatabaseFailure, KeyReadError};
use betterlite_db::combined_key_read::view::ViewError;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::{DatabaseResolver, UncachedKeys, UnwrittenKeys, view_from_text};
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

const DEPRECATED: &str = r#"
CREATE TABLE IF NOT EXISTS "LiteLLM_DeprecatedVerificationToken" (
    "id" TEXT NOT NULL,
    "token" TEXT NOT NULL,
    "active_token_id" TEXT NOT NULL,
    "revoke_at" TIMESTAMP(3) NOT NULL,
    "created_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "LiteLLM_DeprecatedVerificationToken_pkey" PRIMARY KEY ("id"),
    CONSTRAINT "LiteLLM_DeprecatedVerificationToken_token_key" UNIQUE ("token")
);
"#;

const INSERT_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id, models)
    VALUES ($1, 'alice', ARRAY[]::TEXT[])"#;
const INSERT_LIVE_DEPRECATED: &str = r#"INSERT INTO "LiteLLM_DeprecatedVerificationToken"
    (id, token, active_token_id, revoke_at)
    VALUES ('dep-1', $1, $2, '2030-01-01 00:00:00')"#;
const INSERT_EXPIRED_DEPRECATED: &str = r#"INSERT INTO "LiteLLM_DeprecatedVerificationToken"
    (id, token, active_token_id, revoke_at)
    VALUES ('dep-2', $1, $2, '2020-01-01 00:00:00')"#;
const INSERT_EMPTY_DEPRECATED: &str = r#"INSERT INTO "LiteLLM_DeprecatedVerificationToken"
    (id, token, active_token_id, revoke_at)
    VALUES ('dep-3', $1, '', '2030-01-01 00:00:00')"#;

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
    database_with(vec![
        BASELINE.to_owned(),
        SCHEMA.to_owned(),
        DEPRECATED.to_owned(),
    ])
    .await
}

fn resolver_with(pool: &Pool) -> DatabaseResolver {
    DatabaseResolver::with_store(
        Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
        25_usize,
        5.0_f64,
    )
}

#[test]
fn view_from_text_constructs_the_view() {
    let row = r#"{"token":"hash-1","user_id":"alice","litellm_budget_table_max_budget":25.5}"#;
    let view = view_from_text(row).expect("the row decodes");
    let value = serde_json::to_value(&view).expect("the view serializes");
    assert_eq!(value["token"].as_str(), Some("hash-1"));
    assert_eq!(value["user_id"].as_str(), Some("alice"));
    assert_eq!(value["max_budget"].as_f64(), Some(25.5));
}

#[test]
fn invalid_row_json_is_a_data_failure() {
    let error = view_from_text("not json").expect_err("the row does not decode");
    assert!(matches!(
        error,
        KeyReadError::Database(DatabaseFailure::Reported(fault)) if fault.error_type == ErrorType::Data
    ));
}

#[test]
fn a_row_that_is_not_an_object_is_a_view_error() {
    let error = view_from_text("[]").expect_err("the row is not an object");
    assert!(matches!(error, KeyReadError::View(ViewError::NotAnObject)));
}

#[test]
fn a_token_that_is_not_a_string_is_a_view_error() {
    let error = view_from_text(r#"{"token":5}"#).expect_err("the token is not a string");
    assert!(matches!(error, KeyReadError::View(ViewError::Json(_))));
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
async fn the_unwired_ports_answer_the_lookup() {
    assert!(UncachedKeys.read_key("hash-1").await.is_none());
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"token":"hash-1"}"#).expect("the fields decode");
    let mut key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key builds");
    UnwrittenKeys
        .write_key("hash-1", &mut key)
        .await
        .expect("the unwired writer accepts the call");
}

#[tokio::test]
async fn missing_pool_surfaces_a_connect_failure() {
    let resolver =
        DatabaseResolver::with_store(Arc::new(PostgresStore { pool: None }), 25_usize, 5.0_f64);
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
async fn a_stalled_pool_is_a_deadline_failure() {
    let (fixture, pool) = database().await;
    let held = pool.get().await.expect("the test pool connects");
    let resolver = DatabaseResolver::with_store(
        Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
        25_usize,
        0.05_f64,
    );
    let failure = resolver
        .resolve(&hash_token("sk-alice-token"))
        .await
        .expect_err("the pool never answers");
    assert!(matches!(
        failure,
        AuthFailure::Database(fault) if fault.error_type == ErrorType::Deadline
    ));
    drop(held);
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn a_failed_query_is_a_driver_failure() {
    let (fixture, pool) = database_with(vec![BASELINE.to_owned()]).await;
    let resolver = resolver_with(&pool);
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
        .execute(INSERT_KEY, &[&hash])
        .await
        .expect("the key row inserts");
    drop(client);
    let resolver = resolver_with(&pool);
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

async fn seed_rotated_rows(pool: &Pool) -> (String, String, String) {
    let active = hash_token("sk-alice-token");
    let old = hash_token("sk-old-token");
    let expired = hash_token("sk-expired-token");
    let empty = hash_token("sk-empty-token");
    let client = pool.get().await.expect("the test pool connects");
    client
        .execute(INSERT_KEY, &[&active])
        .await
        .expect("the key row inserts");
    client
        .execute(INSERT_LIVE_DEPRECATED, &[&old, &active])
        .await
        .expect("the live grace row inserts");
    client
        .execute(INSERT_EXPIRED_DEPRECATED, &[&expired, &active])
        .await
        .expect("the expired grace row inserts");
    client
        .execute(INSERT_EMPTY_DEPRECATED, &[&empty])
        .await
        .expect("the empty grace row inserts");
    (old, expired, empty)
}

#[tokio::test]
async fn a_rotated_key_reads_its_active_key_within_the_grace_period() {
    let (fixture, pool) = database().await;
    let (old, _, _) = seed_rotated_rows(&pool).await;
    let resolver = resolver_with(&pool);
    let key = resolver
        .resolve(&old)
        .await
        .expect("the grace key resolves");
    assert_eq!(key_identity(&key).user_id.as_deref(), Some("alice"));
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

#[rstest]
#[case::expired("sk-expired-token")]
#[case::empty_active_id("sk-empty-token")]
#[tokio::test]
async fn a_token_past_its_grace_is_refused(#[case] token: &str) {
    let (fixture, pool) = database().await;
    seed_rotated_rows(&pool).await;
    let resolver = resolver_with(&pool);
    let refused = resolver
        .resolve(&hash_token(token))
        .await
        .expect_err("the grace is over");
    assert!(matches!(
        refused,
        AuthFailure::Proxy { exception, .. } if exception.code == "401"
    ));
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn a_failed_grace_lookup_is_skipped() {
    let (fixture, pool) = database_with(vec![BASELINE.to_owned(), SCHEMA.to_owned()]).await;
    let resolver = resolver_with(&pool);
    let failure = resolver
        .resolve(&hash_token("sk-alice-token"))
        .await
        .expect_err("the absent key is still refused");
    assert!(matches!(
        failure,
        AuthFailure::Proxy { exception, .. } if exception.code == "401"
    ));
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

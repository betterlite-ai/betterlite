#![cfg(test)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::auth_reconnect::serving::{ServingEngine, ServingReconnect};
use betterlite_db::auth_reconnect::settings::ReconnectSettings;
use betterlite_db::combined_key_read::error::{DatabaseFailure, KeyReadError};
use betterlite_db::combined_key_read::grace::DeprecatedKeyCache;
use betterlite_db::combined_key_read::ports::{FailureHook, HookFuture, KeyFailureHook};
use betterlite_db::database_refresh::handle::{PoolProvider as _, PoolTransport};
use betterlite_db::database_refresh::native::{NativePool, NativePoolProvider};
use betterlite_db::database_refresh::native_recreate::NativePoolRecreate as _;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::db_lifecycle::read_only::ReconnectControl as _;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use chrono::{TimeDelta, Utc};
use clap::Parser;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_util::task::TaskTracker;

use super::{DatabaseKeySource, ReadFailures};
use crate::auth_key_lookup::reader::KeySource as _;

const LIVE_KEY: &str = "sk-source-live";
const OLD_KEY: &str = "sk-source-old";
const USER_ID: &str = "user-source";

const INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" (user_id) VALUES ($1)"#;
const INSERT_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id, models, spend)
    VALUES ($1, $2, '{}', 1.5)"#;
const INSERT_DEPRECATED: &str = r#"INSERT INTO "LiteLLM_DeprecatedVerificationToken"
    (id, token, active_token_id, revoke_at) VALUES ($1, $2, $3, $4)"#;
const DELETE_DEPRECATED: &str = r#"DELETE FROM "LiteLLM_DeprecatedVerificationToken""#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    pool: Arc<NativePool>,
    fixture: PostgresFixture,
}

impl Database {
    async fn execute(&self, sql: &str, parameters: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.session().await.expect("a pooled client");
        client
            .execute(sql, parameters)
            .await
            .expect("the seed statement");
    }
}

struct NoHook;

impl KeyFailureHook for NoHook {
    fn schedule(&self, _hook: FailureHook) -> HookFuture {
        Box::pin(async {})
    }
}

#[derive(Default)]
struct Alerts(Mutex<Vec<String>>);

impl KeyFailureHook for Alerts {
    fn schedule(&self, hook: FailureHook) -> HookFuture {
        self.0.lock().unwrap().push(hook.message);
        Box::pin(async {})
    }
}

#[tokio::test]
async fn later_data_failure_clears_the_transport_fault_and_both_alerts_run() {
    let database = database().await;
    let client = database.pool.session().await.unwrap();
    let driver = client
        .batch_execute("DO $$ BEGIN RAISE EXCEPTION 'lost' USING ERRCODE = '08006'; END; $$;")
        .await
        .unwrap_err();
    assert_eq!(driver.code().unwrap().code(), "08006");
    let alerts = Alerts::default();
    let failures = ReadFailures {
        hook: &alerts,
        driver: Mutex::new(None),
    };
    let hook = |failure: KeyReadError| FailureHook {
        call_type: "get_data",
        message: failure.class().to_owned(),
        traceback: String::new(),
        duration: Duration::ZERO,
        failure,
    };
    let transport = DatabaseFailure::Driver(Arc::new(DriverError { driver }));
    failures
        .schedule(hook(KeyReadError::Database(transport)))
        .await;
    assert!(failures.driver.lock().unwrap().is_some());
    failures.schedule(hook(KeyReadError::MissingToken)).await;
    assert!(matches!(
        failures.into_error(KeyReadError::MissingToken),
        KeyReadError::MissingToken
    ));
    assert_eq!(
        alerts.0.into_inner().unwrap(),
        ["database", "missing_token"]
    );
}

async fn database() -> Database {
    let url = Environment::parse_from(["auth-key-source-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements()
        .await
        .expect("the pinned schema statements");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("a provisioned database");
    let transport = PoolTransport { max_size: Some(2) };
    let pool = NativePoolProvider
        .build(&fixture.options.url, Some(&transport))
        .expect("a database pool");
    Database {
        pool: Arc::new(pool),
        fixture,
    }
}

fn cache() -> Arc<Mutex<DeprecatedKeyCache>> {
    Arc::new(Mutex::new(DeprecatedKeyCache::default()))
}

fn key_source(writer: &Database, deprecated: Arc<Mutex<DeprecatedKeyCache>>) -> DatabaseKeySource {
    let stores = RoutedStores::writer_only(Arc::new(writer.pool.store()));
    let engine = ServingEngine {
        pool: Arc::clone(&writer.pool),
        availability: Arc::clone(&stores.availability),
        reader: None,
    };
    DatabaseKeySource {
        stores,
        reconnect: Arc::new(ServingReconnect::new(
            engine,
            ReconnectSettings::default(),
            Arc::new(SystemClock),
            Some(writer.fixture.options.url.clone()),
        )),
        hook: Arc::new(NoHook),
        jitter: SystemJitter::try_new().expect("a seeded jitter"),
        tasks: TaskTracker::new(),
        deprecated,
    }
}

// Sequence updates survive the failed statement, so a retry on the stale session cannot return the key.
const STALE_PLAN: &str = r#"
CREATE SEQUENCE key_reads;
CREATE SEQUENCE stale_backend;
CREATE FUNCTION fresh_session() RETURNS boolean LANGUAGE plpgsql AS $$
BEGIN
    IF nextval('key_reads') = 1 THEN
        PERFORM setval('stale_backend', pg_backend_pid());
        RAISE EXCEPTION 'cached plan must not change result type';
    END IF;
    RETURN pg_backend_pid() <> (SELECT last_value FROM stale_backend);
END;
$$;
ALTER TABLE "LiteLLM_VerificationToken" RENAME TO original_tokens;
CREATE VIEW "LiteLLM_VerificationToken" AS SELECT * FROM original_tokens WHERE fresh_session();
"#;

#[tokio::test]
async fn key_source_recreates_a_stale_plan_through_the_serving_reconnect() {
    let database = database().await;
    let stored = hash_token(LIVE_KEY);
    database.execute(INSERT_KEY, &[&stored, &USER_ID]).await;
    let pool = &database.pool;
    let client = pool.session().await.unwrap();
    client.batch_execute(STALE_PLAN).await.unwrap();
    drop(client);
    let source = key_source(&database, cache());
    // A healthy probe starts the cooldown that only the observed stale generation can bypass.
    assert!(source.reconnect.reconnect("initial probe", None).await);
    assert_eq!(pool.observe().generation, 0);
    let view = source
        .read_key(&stored, false, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.token.user_id.as_deref(), Some(USER_ID));
    assert_eq!(view.token.token.unwrap().expose_secret(), stored.as_str());
    assert_eq!(pool.observe().generation, 1);
    let fresh = pool.session().await.unwrap();
    let reads = fresh
        .query_one("SELECT last_value FROM key_reads", &[])
        .await
        .unwrap();
    assert_eq!(reads.get::<_, i64>(0), 2);
}

#[tokio::test]
async fn reads_a_seeded_key() {
    let database = database().await;
    database.execute(INSERT_USER, &[&USER_ID]).await;
    let stored = hash_token(LIVE_KEY);
    database.execute(INSERT_KEY, &[&stored, &USER_ID]).await;
    let source = key_source(&database, cache());
    let view = source
        .read_key(&stored, false, None)
        .await
        .expect("a key read")
        .expect("the seeded key");
    assert_eq!(view.token.token.unwrap().expose_secret(), stored.as_str());
    assert_eq!(view.token.user_id.as_deref(), Some(USER_ID));
    assert_eq!(view.token.spend, Decimal::new(15, 1));
    assert!(view.token.models.is_empty());
}

#[tokio::test]
async fn unknown_key_reads_none() {
    let database = database().await;
    let stored = hash_token(LIVE_KEY);
    database.execute(INSERT_KEY, &[&stored, &USER_ID]).await;
    let source = key_source(&database, cache());
    let unknown = hash_token("sk-source-unknown");
    let found = source
        .read_key(&unknown, false, None)
        .await
        .expect("a key read");
    assert!(found.is_none());
}

#[tokio::test]
async fn writer_pinned_read_finds_the_key() {
    let database = database().await;
    let stored = hash_token(LIVE_KEY);
    database.execute(INSERT_KEY, &[&stored, &USER_ID]).await;
    let source = key_source(&database, cache());
    let view = source
        .read_key(&stored, true, None)
        .await
        .expect("a key read")
        .expect("the pinned read finds the key");
    assert_eq!(view.token.user_id.as_deref(), Some(USER_ID));
}

#[tokio::test]
async fn grace_hits_survive_the_deprecated_row() {
    let database = database().await;
    let live = hash_token(LIVE_KEY);
    database.execute(INSERT_KEY, &[&live, &USER_ID]).await;
    let old = hash_token(OLD_KEY);
    let revoke_at = Utc::now().naive_utc() + TimeDelta::try_hours(1).expect("an hour");
    database
        .execute(
            INSERT_DEPRECATED,
            &[&"dep-source", &old.as_str(), &live.as_str(), &revoke_at],
        )
        .await;
    let source = key_source(&database, cache());
    let first = source
        .read_key(&old, false, None)
        .await
        .expect("a key read")
        .expect("the grace hop resolves the live key");
    assert_eq!(first.token.token.unwrap().expose_secret(), live.as_str());
    database.execute(DELETE_DEPRECATED, &[]).await;
    let second = source
        .read_key(&old, false, None)
        .await
        .expect("a key read")
        .expect("the shared cache resolves the live key");
    assert_eq!(second.token.token.unwrap().expose_secret(), live.as_str());
    let pinned = source.read_key(&old, true, None).await.expect("a key read");
    assert!(pinned.is_none());
    let fresh = key_source(&database, cache());
    let missing = fresh.read_key(&old, false, None).await.expect("a key read");
    assert!(missing.is_none());
}

#[tokio::test]
async fn key_source_reads_the_replica_and_check_db_only_reads_the_writer() {
    let writer = database().await;
    let reader = database().await;
    let hashed = hash_token(LIVE_KEY);
    writer.execute(INSERT_KEY, &[&hashed, &"writer-user"]).await;
    reader.execute(INSERT_KEY, &[&hashed, &"reader-user"]).await;
    let mut source = key_source(&writer, cache());
    source.stores.reader = Arc::new(reader.pool.store());
    let routed = source.read_key(&hashed, false, None).await.unwrap();
    assert_eq!(
        routed.unwrap().token.user_id.as_deref(),
        Some("reader-user")
    );
    let pinned = source.read_key(&hashed, true, None).await.unwrap();
    assert_eq!(
        pinned.unwrap().token.user_id.as_deref(),
        Some("writer-user")
    );
    source
        .stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let degraded = source.read_key(&hashed, false, None).await.unwrap();
    assert_eq!(
        degraded.unwrap().token.user_id.as_deref(),
        Some("writer-user")
    );
}

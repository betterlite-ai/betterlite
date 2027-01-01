#![cfg(test)]

use std::io::Error;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::auth_reconnect::serving::{
    ReaderRecreate, ReaderRecreateFailure, ServingEngine, ServingReconnect,
};
use betterlite_db::auth_reconnect::settings::ReconnectSettings;
use betterlite_db::combined_key_read::error::KeyReadError;
use betterlite_db::combined_key_read::grace::DeprecatedKeyCache;
use betterlite_db::combined_key_read::ports::{FailureHook, HookFuture, KeyFailureHook};
use betterlite_db::database_refresh::handle::{PoolFuture, PoolProvider as _, PoolTransport};
use betterlite_db::database_refresh::native::{NativePool, NativePoolProvider};
use betterlite_db::database_refresh::native_recreate::NativePoolRecreate as _;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::db_lifecycle::read_only::ReconnectControl as _;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use chrono::{TimeDelta, Utc};
use clap::Parser;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_util::task::TaskTracker;

use super::DatabaseKeySource;
use crate::auth_key_lookup::error::transport_fault;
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
    replica: Option<Arc<dyn ReaderRecreate>>,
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
struct Alerts(Mutex<Vec<KeyReadError>>);

impl KeyFailureHook for Alerts {
    fn schedule(&self, hook: FailureHook) -> HookFuture {
        self.0.lock().unwrap().push(hook.failure);
        Box::pin(async {})
    }
}

#[tokio::test]
async fn later_data_failure_clears_the_transport_fault_and_both_alerts_run() {
    let database = database().await;
    let stored = hash_token(LIVE_KEY);
    database.execute(INSERT_KEY, &[&stored, &USER_ID]).await;
    let client = database.pool.session().await.unwrap();
    client
        .batch_execute(
            r#"
        CREATE SEQUENCE attempts;
        CREATE FUNCTION fail_read() RETURNS boolean LANGUAGE plpgsql AS $$
        BEGIN
            IF nextval('attempts') = 1 THEN
                RAISE EXCEPTION 'lost' USING ERRCODE = '08006';
            END IF;
            RAISE EXCEPTION 'invalid' USING ERRCODE = '22000';
        END; $$;
        ALTER TABLE "LiteLLM_VerificationToken" RENAME TO original_tokens;
        CREATE VIEW "LiteLLM_VerificationToken" AS SELECT * FROM original_tokens WHERE fail_read();
    "#,
        )
        .await
        .unwrap();
    let alerts = Arc::new(Alerts::default());
    let mut source = key_source(&database, cache());
    source.hook = Arc::<Alerts>::clone(&alerts);
    let failure = source.read_key(&stored, false, None).await.unwrap_err();
    assert!(transport_fault(&failure).is_none());
    let calls = alerts.0.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(transport_fault(&calls[0]).is_some());
    assert!(transport_fault(&calls[1]).is_none());
    assert!(transport_fault(&calls[2]).is_none());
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
        replica: None,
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
        reader: writer.replica.clone(),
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

struct FailedReplica;

impl ReaderRecreate for FailedReplica {
    fn recreate(&self) -> PoolFuture<'_, (), ReaderRecreateFailure> {
        Box::pin(async {
            Err(ReaderRecreateFailure {
                source: Arc::new(Error::other("replica unavailable")),
            })
        })
    }
}

#[tokio::test]
async fn cached_plan_retry_uses_the_writer_after_replica_recreation_fails() {
    let (writer, reader, source) = key_databases(Some(Arc::new(FailedReplica))).await;
    let hash = hash_token(LIVE_KEY);
    writer.execute(INSERT_KEY, &[&hash, &"writer"]).await;
    reader.execute(INSERT_KEY, &[&hash, &"replica"]).await;
    let client = reader.pool.session().await.unwrap();
    client.batch_execute(STALE_PLAN).await.unwrap();
    let result = source.read_key(&hash, false, None).await.unwrap().unwrap();
    assert_eq!(result.token.user_id.as_deref(), Some("writer"));
    let reads = client
        .query_one("SELECT last_value FROM key_reads", &[])
        .await
        .unwrap();
    assert_eq!(reads.get::<_, i64>(0), 1);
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

async fn seed_redirect(database: &Database, old: &str, live: &str) {
    database.execute(INSERT_KEY, &[&live, &USER_ID]).await;
    let revoke_at = Utc::now()
        .naive_utc()
        .checked_add_signed(TimeDelta::try_hours(1).expect("an hour"))
        .expect("the revocation time fits");
    database
        .execute(INSERT_DEPRECATED, &[&"dep-source", &old, &live, &revoke_at])
        .await;
}

#[tokio::test]
async fn deprecated_query_transport_failure_is_a_key_miss() {
    let database = database().await;
    let old = hash_token(OLD_KEY);
    seed_redirect(&database, &old, &hash_token(LIVE_KEY)).await;
    let client = database.pool.session().await.unwrap();
    client
        .batch_execute(
            r#"
        CREATE SEQUENCE grace_reads;
        CREATE FUNCTION fail_grace() RETURNS boolean LANGUAGE plpgsql AS $$
        BEGIN
            PERFORM nextval('grace_reads');
            RAISE EXCEPTION 'lost' USING ERRCODE = '08006';
        END; $$;
        ALTER TABLE "LiteLLM_DeprecatedVerificationToken" RENAME TO original_grace;
        CREATE VIEW "LiteLLM_DeprecatedVerificationToken" AS SELECT * FROM original_grace WHERE fail_grace();
    "#,
        )
        .await
        .unwrap();
    let source = key_source(&database, cache());
    let found = source.read_key(&old, false, None).await.unwrap();
    assert!(found.is_none());
    let reads = client
        .query_one("SELECT last_value FROM grace_reads WHERE is_called", &[])
        .await
        .unwrap();
    assert_eq!(reads.get::<_, i64>(0), 1);
}

#[tokio::test]
async fn grace_hits_survive_the_deprecated_row() {
    let database = database().await;
    let old = hash_token(OLD_KEY);
    let live = hash_token(LIVE_KEY);
    seed_redirect(&database, &old, &live).await;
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

async fn key_databases(
    replica: Option<Arc<dyn ReaderRecreate>>,
) -> (Database, Database, DatabaseKeySource) {
    let mut writer = database().await;
    writer.replica = replica;
    let reader = database().await;
    let mut source = key_source(&writer, cache());
    source.stores.reader = Arc::new(reader.pool.store());
    (writer, reader, source)
}

#[tokio::test]
async fn deprecated_key_and_active_token_follow_the_same_route() {
    let (writer, reader, source) = key_databases(None).await;
    let old = hash_token(OLD_KEY);
    let primary = hash_token("sk-primary-live");
    let replica = hash_token("sk-replica-live");
    seed_redirect(&writer, &old, &primary).await;
    seed_redirect(&reader, &old, &replica).await;
    let routed = source.read_key(&old, false, None).await.unwrap().unwrap();
    assert_eq!(
        routed.token.token.unwrap().expose_secret(),
        replica.as_str()
    );
    let pinned = source.read_key(&old, true, None).await.unwrap().unwrap();
    assert_eq!(
        pinned.token.token.unwrap().expose_secret(),
        primary.as_str()
    );
    source
        .stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let fresh = DatabaseKeySource {
        deprecated: cache(),
        ..source
    };
    let fallback = fresh.read_key(&old, false, None).await.unwrap().unwrap();
    assert_eq!(
        fallback.token.token.unwrap().expose_secret(),
        primary.as_str()
    );
}

#[tokio::test]
async fn key_source_reads_the_replica_and_check_db_only_reads_the_writer() {
    let (writer, reader, source) = key_databases(None).await;
    let hashed = hash_token(LIVE_KEY);
    writer.execute(INSERT_KEY, &[&hashed, &"writer-user"]).await;
    reader.execute(INSERT_KEY, &[&hashed, &"reader-user"]).await;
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

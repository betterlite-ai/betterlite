#![cfg(test)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use betterlite_db::combined_key_read::grace::DeprecatedKeyCache;
use betterlite_db::combined_key_read::ports::{FailureHook, HookFuture, KeyFailureHook};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use chrono::{TimeDelta, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;
use tokio_util::task::TaskTracker;

use super::DatabaseKeySource;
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
    pool: Pool,
    _fixture: PostgresFixture,
}

impl Database {
    async fn execute(&self, sql: &str, parameters: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.expect("a pooled client");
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
    let manager = Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("a database url"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(2)
        .build()
        .expect("a database pool");
    Database {
        pool,
        _fixture: fixture,
    }
}

fn cache() -> Arc<Mutex<DeprecatedKeyCache>> {
    Arc::new(Mutex::new(DeprecatedKeyCache::default()))
}

fn store_of(database: &Database) -> Arc<PostgresStore> {
    Arc::new(PostgresStore {
        pool: Some(database.pool.clone()),
    })
}

fn key_source(
    database: &Database,
    deprecated: Arc<Mutex<DeprecatedKeyCache>>,
) -> DatabaseKeySource {
    source_over(RoutedStores::writer_only(store_of(database)), deprecated)
}

fn source_over(
    stores: RoutedStores,
    deprecated: Arc<Mutex<DeprecatedKeyCache>>,
) -> DatabaseKeySource {
    DatabaseKeySource {
        stores,
        hook: Arc::new(NoHook),
        jitter: SystemJitter::try_new().expect("a seeded jitter"),
        tasks: TaskTracker::new(),
        deprecated,
    }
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
async fn grace_hits_survive_the_deprecated_row() {
    let database = database().await;
    let live = hash_token(LIVE_KEY);
    let old = hash_token(OLD_KEY);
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

async fn key_databases() -> (Database, Database, RoutedStores) {
    let writer = database().await;
    let reader = database().await;
    let stores = RoutedStores {
        writer: store_of(&writer),
        reader: store_of(&reader),
        availability: Arc::new(Availability::default()),
    };
    (writer, reader, stores)
}

#[tokio::test]
async fn deprecated_key_and_active_token_follow_the_same_route() {
    let (writer, reader, stores) = key_databases().await;
    let old = hash_token(OLD_KEY);
    let primary = hash_token("sk-primary-live");
    let replica = hash_token("sk-replica-live");
    seed_redirect(&writer, &old, &primary).await;
    seed_redirect(&reader, &old, &replica).await;
    let source = source_over(stores.clone(), cache());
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
    stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let fresh = source_over(stores, cache());
    let fallback = fresh.read_key(&old, false, None).await.unwrap().unwrap();
    assert_eq!(
        fallback.token.token.unwrap().expose_secret(),
        primary.as_str()
    );
}

#[tokio::test]
async fn key_source_reads_the_replica_and_check_db_only_reads_the_writer() {
    let (writer, reader, stores) = key_databases().await;
    let hashed = hash_token(LIVE_KEY);
    writer.execute(INSERT_KEY, &[&hashed, &"writer-user"]).await;
    reader.execute(INSERT_KEY, &[&hashed, &"reader-user"]).await;
    let source = source_over(stores.clone(), cache());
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
    stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let degraded = source.read_key(&hashed, false, None).await.unwrap();
    assert_eq!(
        degraded.unwrap().token.user_id.as_deref(),
        Some("writer-user")
    );
}

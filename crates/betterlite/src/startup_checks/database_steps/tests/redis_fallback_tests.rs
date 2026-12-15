use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use deadpool_postgres::{Manager, Pool};
use secrecy::ExposeSecret as _;
use tokio::time::{sleep, timeout};
use tokio_postgres::{Config as PgConfig, NoTls};

use super::super::redis_block;
use super::support::capture_logs;
use super::{ConfigDatabase, config_database, stalled_handle};

fn block_json(port: u16) -> String {
    format!(r#"{{"coordination_redis": {{"host": "127.0.0.1", "port": {port}}}}}"#)
}

fn single_connection_reader(database: &ConfigDatabase) -> (PostgresStore, Pool) {
    let pg_config: PgConfig = database
        .fixture
        .options
        .url
        .expose_secret()
        .parse()
        .unwrap();
    let pool = Pool::builder(Manager::new(pg_config, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    (store, pool)
}

#[tokio::test]
async fn persisted_redis_uses_the_available_reader_before_the_writer() {
    let writer = config_database(&block_json(6381)).await;
    let reader = config_database(&block_json(6382)).await;
    let flags = Availability::default();
    let client = PrismaClient {
        writer: writer.handle.store.as_ref(),
        reader: reader.handle.store.as_ref(),
        availability: &flags,
    };
    let selected = redis_block(Some(client)).await.unwrap();
    assert_eq!(
        selected.value.get("port").and_then(JsonValue::as_i64),
        Some(6382)
    );
    flags.reader_unavailable.store(true, Ordering::SeqCst);
    let fallback = PrismaClient {
        writer: writer.handle.store.as_ref(),
        reader: reader.handle.store.as_ref(),
        availability: &flags,
    };
    let selected_fallback = redis_block(Some(fallback)).await.unwrap();
    assert_eq!(
        selected_fallback
            .value
            .get("port")
            .and_then(JsonValue::as_i64),
        Some(6381)
    );
    reader.close().await;
    writer.close().await;
}

#[tokio::test(start_paused = true)]
async fn stalled_redis_checkout_times_out_with_a_warning() {
    let handle = stalled_handle();
    let flags = Availability::default();
    let (logs, _guard) = capture_logs();
    let client = PrismaClient {
        writer: handle.store.as_ref(),
        reader: handle.store.as_ref(),
        availability: &flags,
    };
    assert!(redis_block(Some(client)).await.is_none());
    assert!(
        logs.contents()
            .contains("Could not read coordination_redis from the database: the lookup timed out")
    );
}

#[tokio::test]
async fn stalled_redis_query_times_out_with_a_warning() {
    let writer = config_database(&block_json(6381)).await;
    let reader_database = config_database(&block_json(6382)).await;
    let mut blocker = reader_database.handle.store.session().await.unwrap();
    let tx = blocker.transaction().await.unwrap();
    tx.batch_execute(r#"LOCK TABLE "LiteLLM_Config" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let (reader, reader_pool) = single_connection_reader(&reader_database);
    let flags = Availability::default();
    let (logs, _guard) = capture_logs();
    let client = PrismaClient {
        writer: writer.handle.store.as_ref(),
        reader: &reader,
        availability: &flags,
    };
    let started = Instant::now();
    assert!(redis_block(Some(client)).await.is_none());
    assert!(started.elapsed() >= Duration::from_secs(4));
    assert!(
        logs.contents()
            .contains("Could not read coordination_redis from the database: the lookup timed out")
    );
    let ready = timeout(Duration::from_secs(2), async {
        let session = reader.session().await.unwrap();
        let row = session.query_one("SELECT 1 AS ready", &[]).await.unwrap();
        row.get::<_, i32>(0)
    })
    .await
    .expect("a fresh session answers on the single-connection pool while the lock is held");
    assert_eq!(ready, 1_i32);
    tx.rollback().await.unwrap();
    drop(blocker);
    drop(reader);
    reader_pool.close();
    sleep(Duration::from_millis(50)).await;
    reader_database.close().await;
    writer.close().await;
}

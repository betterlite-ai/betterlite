use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::{MAX_CONFIG_VALUE_BYTES, MAX_CONFIG_VALUE_DEPTH};
use deadpool_postgres::{Manager, Pool};
use tokio::time::{sleep, timeout};
use tokio_postgres::NoTls;

use super::super::redis_block;
use super::support::capture_logs;
use super::{ConfigDatabase, config_database, execute_sql, stalled_handle};

fn block_json(port: u16) -> String {
    format!(r#"{{"coordination_redis": {{"host": "127.0.0.1", "port": {port}}}}}"#)
}

fn single_connection_reader(database: &ConfigDatabase) -> (PostgresStore, Pool) {
    let pool = Pool::builder(Manager::new(database.fixture.options.config.clone(), NoTls))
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

const UPDATE_NATIVE: &str = r#"UPDATE "LiteLLM_Config" SET "param_value" = $1::text::jsonb WHERE "param_name" = 'general_settings'"#;
const UPDATE_ENCODED: &str = r#"UPDATE "LiteLLM_Config" SET "param_value" = to_jsonb($1::text) WHERE "param_name" = 'general_settings'"#;

#[tokio::test]
async fn oversized_native_settings_warn_and_fall_back() {
    let database = config_database(&block_json(6381)).await;
    let oversized = format!(
        r#"{{"coordination_redis": {{"port": 6381}}, "padding": "{}"}}"#,
        "x".repeat(MAX_CONFIG_VALUE_BYTES)
    );
    execute_sql(&database.handle.store, UPDATE_NATIVE, &[&oversized]).await;
    let flags = Availability::default();
    let (logs, _guard) = capture_logs();
    let client = PrismaClient {
        writer: database.handle.store.as_ref(),
        reader: database.handle.store.as_ref(),
        availability: &flags,
    };
    assert!(redis_block(Some(client)).await.is_none());
    let logged = logs.contents();
    assert!(
        logged.contains("Could not read coordination_redis from the database: config value is ")
    );
    assert!(logged.contains("over the 1048576 byte limit"));
    database.close().await;
}

#[tokio::test]
async fn over_deep_native_settings_warn_and_fall_back() {
    let database = config_database(&block_json(6381)).await;
    let depth = MAX_CONFIG_VALUE_DEPTH + 1;
    let nested = format!(
        r#"{{"coordination_redis": {{"port": 6381}}, "deep": {}{}}}"#,
        "[".repeat(depth),
        "]".repeat(depth)
    );
    execute_sql(&database.handle.store, UPDATE_NATIVE, &[&nested]).await;
    let flags = Availability::default();
    let (logs, _guard) = capture_logs();
    let client = PrismaClient {
        writer: database.handle.store.as_ref(),
        reader: database.handle.store.as_ref(),
        availability: &flags,
    };
    assert!(redis_block(Some(client)).await.is_none());
    assert!(logs.contents().contains(
        "Could not read coordination_redis from the database: config value exceeds JSON depth 64"
    ));
    database.close().await;
}

#[tokio::test]
async fn encoded_string_settings_decode_and_respect_the_limits() {
    let database = config_database(&block_json(6381)).await;
    let encoded = block_json(6382);
    execute_sql(&database.handle.store, UPDATE_ENCODED, &[&encoded]).await;
    let flags = Availability::default();
    let client = PrismaClient {
        writer: database.handle.store.as_ref(),
        reader: database.handle.store.as_ref(),
        availability: &flags,
    };
    let selected = redis_block(Some(client)).await.unwrap();
    assert_eq!(
        selected.value.get("port").and_then(JsonValue::as_i64),
        Some(6382)
    );
    let oversized = format!(
        r#"{{"coordination_redis": {{"port": 6381}}, "padding": "{}"}}"#,
        "x".repeat(MAX_CONFIG_VALUE_BYTES)
    );
    execute_sql(&database.handle.store, UPDATE_ENCODED, &[&oversized]).await;
    let (logs, _guard) = capture_logs();
    let oversized_client = PrismaClient {
        writer: database.handle.store.as_ref(),
        reader: database.handle.store.as_ref(),
        availability: &flags,
    };
    assert!(redis_block(Some(oversized_client)).await.is_none());
    assert!(logs.contents().contains("over the 1048576 byte limit"));
    database.close().await;
}

#[tokio::test]
async fn over_deep_encoded_settings_warn_and_fall_back() {
    let database = config_database(&block_json(6381)).await;
    let depth = MAX_CONFIG_VALUE_DEPTH + 1;
    let nested = format!(
        r#"{{"coordination_redis": {{"port": 6381}}, "deep": {}{}}}"#,
        "[".repeat(depth),
        "]".repeat(depth)
    );
    execute_sql(&database.handle.store, UPDATE_ENCODED, &[&nested]).await;
    let flags = Availability::default();
    let (logs, _guard) = capture_logs();
    let client = PrismaClient {
        writer: database.handle.store.as_ref(),
        reader: database.handle.store.as_ref(),
        availability: &flags,
    };
    assert!(redis_block(Some(client)).await.is_none());
    assert!(
        logs.contents()
            .contains("config value exceeds JSON depth 64")
    );
    database.close().await;
}

#[tokio::test]
async fn encoded_setting_at_the_byte_limit_decodes() {
    let database = config_database(&block_json(6381)).await;
    let base = format!(
        r#"{{"coordination_redis": {{"port": 6381}}, "padding": "{}"}}"#,
        ""
    );
    let padding = MAX_CONFIG_VALUE_BYTES - base.len();
    let exact = format!(
        r#"{{"coordination_redis": {{"port": 6381}}, "padding": "{}"}}"#,
        "x".repeat(padding)
    );
    assert_eq!(exact.len(), MAX_CONFIG_VALUE_BYTES);
    execute_sql(&database.handle.store, UPDATE_ENCODED, &[&exact]).await;
    let flags = Availability::default();
    let client = PrismaClient {
        writer: database.handle.store.as_ref(),
        reader: database.handle.store.as_ref(),
        availability: &flags,
    };
    let selected = redis_block(Some(client)).await.unwrap();
    assert_eq!(
        selected.value.get("port").and_then(JsonValue::as_i64),
        Some(6381)
    );
    database.close().await;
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

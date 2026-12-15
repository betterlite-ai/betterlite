use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use tokio::time::sleep;

use super::super::redis_block;
use super::support::capture_logs;
use super::{config_database, stalled_handle};

fn block_json(port: u16) -> String {
    format!(r#"{{"coordination_redis": {{"host": "127.0.0.1", "port": {port}}}}}"#)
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
    let reader = config_database(&block_json(6382)).await;
    let mut blocker = reader.handle.store.session().await.unwrap();
    let tx = blocker.transaction().await.unwrap();
    tx.batch_execute(r#"LOCK TABLE "LiteLLM_Config" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let flags = Availability::default();
    let (logs, _guard) = capture_logs();
    let client = PrismaClient {
        writer: writer.handle.store.as_ref(),
        reader: reader.handle.store.as_ref(),
        availability: &flags,
    };
    let started = Instant::now();
    assert!(redis_block(Some(client)).await.is_none());
    assert!(started.elapsed() >= Duration::from_secs(4));
    assert!(
        logs.contents()
            .contains("Could not read coordination_redis from the database: the lookup timed out")
    );
    tx.rollback().await.unwrap();
    drop(blocker);
    sleep(Duration::from_millis(50)).await;
    reader.close().await;
    writer.close().await;
}

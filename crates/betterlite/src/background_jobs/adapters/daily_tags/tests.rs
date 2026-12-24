#![cfg(test)]
#![allow(
    clippy::disallowed_types,
    reason = "the tag adapter tests build Started.spend_runtime's OnceLock slot, which the lifespan start fills once the runtime is installed"
)]

use std::sync::{Arc, OnceLock, PoisonError};

use betterlite_db::daily_spend_sql::entities::SpendRow;
use betterlite_db::daily_spend_sql::values::SpendColumnValue;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{NoPodLockEventSink, PodLockManager};
use betterlite_db::spend_flush::redis::DAILY_TAG_SPEND_JOB_NAME;
use betterlite_db::spend_log_storage::rows::writer::NoSpendLogFailureSink;
use betterlite_db::spend_queues::daily::DailySpendUpdate;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server::spend::runtime::SpendRuntime;
use rust_decimal::Decimal;
use uuid::Uuid;

use super::{MemoryDailyTags, RedisDailyTags};
use crate::background_jobs::adapters::spend_flush::tests::support::{
    Database, flush_parts, redis_cache, spend_runtime,
};
use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::ports::DailyTagCommitPort as _;

const TAG_SPEND: &str = r#"SELECT spend::text FROM "LiteLLM_DailyTagSpend" WHERE tag = 'tag-1'"#;
const TAG_ROWS: &str = r#"SELECT count(*)::text FROM "LiteLLM_DailyTagSpend""#;

fn daily_tag_row() -> DailySpendUpdate {
    let row = SpendRow::from([
        ("tag".to_owned(), SpendColumnValue::Text("tag-1".to_owned())),
        (
            "date".to_owned(),
            SpendColumnValue::Text("2026-01-02".to_owned()),
        ),
        (
            "api_key".to_owned(),
            SpendColumnValue::Text("k1".to_owned()),
        ),
        (
            "model".to_owned(),
            SpendColumnValue::Text("model-1".to_owned()),
        ),
        (
            "custom_llm_provider".to_owned(),
            SpendColumnValue::Text("openai".to_owned()),
        ),
        ("spend".to_owned(), SpendColumnValue::Decimal(Decimal::ONE)),
    ]);
    DailySpendUpdate::from([("tag-1_2026-01-02_k1_model-1_openai".to_owned(), row)])
}

fn installed(runtime: &Arc<SpendRuntime>) -> Arc<OnceLock<Arc<SpendRuntime>>> {
    Arc::new(OnceLock::from(Arc::clone(runtime)))
}

async fn assert_tag_queue_drained(runtime: &SpendRuntime) {
    let left = runtime
        .daily
        .tag
        .flush_aggregated_daily_rows()
        .await
        .unwrap();
    assert!(left.is_empty());
}

fn cancel_runtime(runtime: &SpendRuntime) {
    runtime
        .sender
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    runtime.shutdown_signal.cancel();
    runtime.tasks.close();
}

#[tokio::test]
async fn memory_daily_tags_commit_the_tag_queue() {
    let database = Database::open().await;
    let runtime = spend_runtime(None);
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    let tags = MemoryDailyTags {
        runtime: installed(&runtime),
        parts: Arc::clone(&flush.daily),
    };
    runtime.daily.tag.add_update(daily_tag_row()).await.unwrap();
    tags.commit_daily_tag_spend(3).await.unwrap();
    assert_eq!(database.text(TAG_SPEND).await.as_deref(), Some("1"));
    assert_tag_queue_drained(&runtime).await;
    database.close().await;
}

#[tokio::test]
async fn memory_daily_tags_commit_after_the_runtime_signal_is_cancelled() {
    let database = Database::open().await;
    let runtime = spend_runtime(None);
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    let tags = MemoryDailyTags {
        runtime: installed(&runtime),
        parts: Arc::clone(&flush.daily),
    };
    cancel_runtime(&runtime);
    runtime.tasks.wait().await;
    runtime.daily.tag.add_update(daily_tag_row()).await.unwrap();
    tags.commit_daily_tag_spend(3).await.unwrap();
    assert_eq!(database.text(TAG_SPEND).await.as_deref(), Some("1"));
    assert_tag_queue_drained(&runtime).await;
    database.close().await;
}

#[tokio::test]
async fn daily_tags_without_a_runtime_commit_nothing() {
    let database = Database::open().await;
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    let slot: Arc<OnceLock<Arc<SpendRuntime>>> = Arc::new(OnceLock::new());
    let redis = RedisDailyTags {
        runtime: Arc::clone(&slot),
        parts: Arc::clone(&flush.daily),
    };
    let memory = MemoryDailyTags {
        runtime: Arc::clone(&slot),
        parts: Arc::clone(&flush.daily),
    };
    redis.commit_daily_tag_spend(3).await.unwrap();
    memory.commit_daily_tag_spend(3).await.unwrap();
    assert_eq!(database.text(TAG_ROWS).await.as_deref(), Some("0"));
    assert!(slot.get().is_none());
    database.close().await;
}

#[tokio::test]
async fn daily_tags_read_the_runtime_slot_on_every_call() {
    let database = Database::open().await;
    let runtime = spend_runtime(None);
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    let slot: Arc<OnceLock<Arc<SpendRuntime>>> = Arc::new(OnceLock::new());
    let tags = MemoryDailyTags {
        runtime: Arc::clone(&slot),
        parts: Arc::clone(&flush.daily),
    };
    runtime.daily.tag.add_update(daily_tag_row()).await.unwrap();
    tags.commit_daily_tag_spend(3).await.unwrap();
    assert_eq!(database.text(TAG_SPEND).await, None);
    slot.set(Arc::clone(&runtime))
        .unwrap_or_else(|_| panic!("the runtime slot was already set"));
    tags.commit_daily_tag_spend(3).await.unwrap();
    assert_eq!(database.text(TAG_SPEND).await.as_deref(), Some("1"));
    assert_tag_queue_drained(&runtime).await;
    database.close().await;
}

#[tokio::test]
async fn memory_daily_tags_report_a_failed_tag_commit() {
    let database = Database::open().await;
    let runtime = spend_runtime(None);
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    let tags = MemoryDailyTags {
        runtime: installed(&runtime),
        parts: Arc::clone(&flush.daily),
    };
    runtime.daily.tag.add_update(daily_tag_row()).await.unwrap();
    runtime.daily.tag.add_update(daily_tag_row()).await.unwrap();
    let error = tags.commit_daily_tag_spend(3).await.unwrap_err();
    assert!(matches!(error, JobBodyError::Message { .. }));
    database.close().await;
}

#[tokio::test]
async fn redis_daily_tags_commit_the_tag_queue() {
    let redis = RedisFixture::start().await.unwrap();
    let database = Database::open().await;
    let runtime = spend_runtime(Some(redis_cache(&redis).await));
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    let tags = RedisDailyTags {
        runtime: installed(&runtime),
        parts: Arc::clone(&flush.daily),
    };
    runtime.daily.tag.add_update(daily_tag_row()).await.unwrap();
    tags.commit_daily_tag_spend(3).await.unwrap();
    assert_eq!(database.text(TAG_SPEND).await.as_deref(), Some("1"));
    let left = runtime.redis_buffer.drain_daily_tags().await.unwrap();
    assert!(left.unwrap_or_default().is_empty());
    database.close().await;
}

#[tokio::test]
async fn redis_daily_tags_publish_the_tag_cohort_when_another_pod_holds_the_lease() {
    let redis = RedisFixture::start().await.unwrap();
    let database = Database::open().await;
    let cache = redis_cache(&redis).await;
    let holder = PodLockManager::new(
        Some(Arc::new(RedisLockCache {
            cache: Arc::clone(&cache),
        })),
        60,
        Arc::new(NoPodLockEventSink),
        PodId::try_from(Uuid::new_v4()).unwrap(),
    );
    let held = holder
        .acquire_lock(DAILY_TAG_SPEND_JOB_NAME, None, true)
        .await;
    assert_eq!(held, Some(true));
    let runtime = spend_runtime(Some(cache));
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    let tags = RedisDailyTags {
        runtime: installed(&runtime),
        parts: Arc::clone(&flush.daily),
    };
    runtime.daily.tag.add_update(daily_tag_row()).await.unwrap();
    tags.commit_daily_tag_spend(3).await.unwrap();
    assert_eq!(database.text(TAG_ROWS).await.as_deref(), Some("0"));
    let cohort = runtime
        .redis_buffer
        .drain_daily_tags()
        .await
        .unwrap()
        .expect("the tag cohort must be published to Redis");
    assert_eq!(cohort.len(), 1);
    assert!(cohort.contains_key("tag-1_2026-01-02_k1_model-1_openai"));
    holder.release_lock(DAILY_TAG_SPEND_JOB_NAME).await;
    database.close().await;
}

#[tokio::test]
async fn redis_daily_tags_commit_after_the_runtime_signal_is_cancelled() {
    let redis = RedisFixture::start().await.unwrap();
    let database = Database::open().await;
    let runtime = spend_runtime(Some(redis_cache(&redis).await));
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    let tags = RedisDailyTags {
        runtime: installed(&runtime),
        parts: Arc::clone(&flush.daily),
    };
    cancel_runtime(&runtime);
    runtime.tasks.wait().await;
    runtime.daily.tag.add_update(daily_tag_row()).await.unwrap();
    tags.commit_daily_tag_spend(3).await.unwrap();
    assert_eq!(database.text(TAG_SPEND).await.as_deref(), Some("1"));
    database.close().await;
}

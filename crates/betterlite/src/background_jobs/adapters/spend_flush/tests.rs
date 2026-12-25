#![cfg(test)]
#![expect(
    clippy::disallowed_types,
    reason = "the slot tests build Started.spend_runtime's OnceLock slot, which the lifespan start fills once the runtime is installed"
)]

pub(crate) mod support;

use std::sync::{Arc, OnceLock, PoisonError};

use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{NoPodLockEventSink, PodLockManager};
use betterlite_db::spend_flush::redis::DB_SPEND_UPDATE_JOB_NAME;
use betterlite_db::spend_log_storage::rows::writer::NoSpendLogFailureSink;
use betterlite_db::spend_queues::entity::{EntityType, SpendAmount, SpendUpdateQueueItem};
use betterlite_db::tool_discovery::ToolDiscoveryItem;
use betterlite_db::window_queue::WindowSpendTransaction;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server::spend::runtime::SpendRuntime;
use rstest::rstest;
use rust_decimal::Decimal;
use uuid::Uuid;

use self::support::{
    Database, RecordingFailures, SEED_SQL, daily_user_row, flush_parts, redis_cache, spend_runtime,
};
use super::{RuntimeSpendPass, SpendBuffer, SpendFlushError, commit_spend};
use crate::background_jobs::adapters::reset_caches::tests::cache_user_api_key;
use crate::background_jobs::bodies::ports::SpendFlushPassPort as _;

const KEY_SPEND: &str = r#"SELECT spend::text FROM "LiteLLM_VerificationToken" WHERE token = 'k1'"#;
const USER_SPEND: &str = r#"SELECT spend::text FROM "LiteLLM_UserTable" WHERE user_id = 'u1'"#;
const MEMBER_SPEND: &str =
    r#"SELECT spend::text FROM "LiteLLM_TeamMembership" WHERE team_id = 't1' AND user_id = 'u1'"#;
const DAILY_USER_SPEND: &str =
    r#"SELECT spend::text FROM "LiteLLM_DailyUserSpend" WHERE user_id = 'u1' AND api_key = 'k1'"#;
const WINDOW_SPEND: &str = r#"SELECT spend::text FROM "LiteLLM_BudgetWindowSpend" WHERE entity_type = 'user' AND entity_id = 'u1' AND window_duration = '1h'"#;
const DISCOVERED_TOOL: &str =
    r#"SELECT origin FROM "LiteLLM_ToolTable" WHERE tool_name = 'b10381-search'"#;

pub(crate) async fn queue_spend(runtime: &SpendRuntime, entity_type: EntityType, entity_id: &str) {
    runtime
        .entity
        .add_update(SpendUpdateQueueItem {
            entity_type: Some(entity_type),
            entity_id: Some(entity_id.to_owned()),
            response_cost: Some(SpendAmount(Decimal::new(5, 1))),
        })
        .await
        .unwrap();
}

async fn queue_daily_window_and_tool(runtime: &SpendRuntime) {
    runtime
        .daily
        .user
        .add_update(daily_user_row())
        .await
        .unwrap();
    runtime
        .window
        .add_update(WindowSpendTransaction {
            entity_type: "user".to_owned(),
            entity_id: "u1".to_owned(),
            window_duration: "1h".to_owned(),
            window_start: "2026-01-01T00:00:00.000000".to_owned(),
            spend: SpendAmount(Decimal::new(25, 1)),
            started_at: Some("2026-01-01T00:00:30.000000".to_owned()),
        })
        .await
        .unwrap();
    runtime
        .discovery
        .add_update(ToolDiscoveryItem {
            tool_name: Some("b10381-search".to_owned()),
            origin: Some("mcp".to_owned()),
            created_by: None,
            key_hash: None,
            team_id: None,
            key_alias: None,
            user_agent: None,
        })
        .await;
}

async fn assert_queues_drained(runtime: &SpendRuntime) {
    let entity = runtime.entity.flush_aggregated_transactions().unwrap();
    assert!(entity.key_list_transactions.is_empty());
    assert!(entity.user_list_transactions.is_empty());
    let daily = runtime
        .daily
        .user
        .flush_aggregated_daily_rows()
        .await
        .unwrap();
    assert!(daily.is_empty());
    assert!(runtime.window.flush().unwrap().is_empty());
    assert!(runtime.discovery.flush().is_empty());
}

async fn seeded_database() -> Database {
    let database = Database::open().await;
    database.execute(SEED_SQL).await;
    database
}

fn installed(runtime: &Arc<SpendRuntime>) -> Arc<OnceLock<Arc<SpendRuntime>>> {
    Arc::new(OnceLock::from(Arc::clone(runtime)))
}

#[tokio::test]
async fn memory_pass_commits_entity_and_daily_spend() {
    let database = seeded_database().await;
    let runtime = spend_runtime(None);
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    queue_spend(&runtime, EntityType::Key, "k1").await;
    queue_spend(&runtime, EntityType::User, "u1").await;
    queue_daily_window_and_tool(&runtime).await;
    commit_spend(&runtime, &flush, SpendBuffer::Memory, 3)
        .await
        .unwrap();
    assert_eq!(database.text(KEY_SPEND).await.as_deref(), Some("1.5"));
    assert_eq!(database.text(USER_SPEND).await.as_deref(), Some("1.5"));
    assert_eq!(database.text(DAILY_USER_SPEND).await.as_deref(), Some("1"));
    assert_eq!(database.text(WINDOW_SPEND).await.as_deref(), Some("2.5"));
    assert_eq!(database.text(DISCOVERED_TOOL).await.as_deref(), Some("mcp"));
    assert_queues_drained(&runtime).await;
    database.close().await;
}

#[tokio::test]
async fn memory_pass_commits_after_the_runtime_signal_is_cancelled() {
    let database = seeded_database().await;
    let runtime = spend_runtime(None);
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    runtime
        .sender
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    runtime.shutdown_signal.cancel();
    runtime.tasks.close();
    runtime.tasks.wait().await;
    runtime
        .daily
        .user
        .add_update(daily_user_row())
        .await
        .unwrap();
    commit_spend(&runtime, &flush, SpendBuffer::Memory, 3)
        .await
        .unwrap();
    assert_eq!(database.text(DAILY_USER_SPEND).await.as_deref(), Some("1"));
    let left = runtime
        .daily
        .user
        .flush_aggregated_daily_rows()
        .await
        .unwrap();
    assert!(left.is_empty());
    database.close().await;
}

#[tokio::test]
async fn memory_pass_reports_a_failed_commit() {
    let database = seeded_database().await;
    database
        .execute(r#"DROP TABLE "LiteLLM_VerificationToken" CASCADE"#)
        .await;
    let runtime = spend_runtime(None);
    let failures = Arc::new(RecordingFailures::default());
    let flush = flush_parts(&database.store, Arc::<RecordingFailures>::clone(&failures));
    queue_spend(&runtime, EntityType::Key, "k1").await;
    let error = commit_spend(&runtime, &flush, SpendBuffer::Memory, 0)
        .await
        .unwrap_err();
    assert!(matches!(error, SpendFlushError::Memory(_)));
    let events = failures.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].call_type, "update_spend");
    database.close().await;
}

#[tokio::test]
async fn memory_pass_evicts_the_committed_membership() {
    let database = seeded_database().await;
    let runtime = spend_runtime(None);
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    cache_user_api_key(&flush.user_api_keys, "team_membership:u1:t1").await;
    cache_user_api_key(&flush.user_api_keys, "team_membership:u2:t1").await;
    queue_spend(&runtime, EntityType::TeamMember, "team_id::t1::user_id::u1").await;
    commit_spend(&runtime, &flush, SpendBuffer::Memory, 3)
        .await
        .unwrap();
    assert_eq!(database.text(MEMBER_SPEND).await.as_deref(), Some("1.5"));
    let evicted = flush
        .user_api_keys
        .async_get("team_membership:u1:t1", true)
        .await;
    assert_eq!(evicted, None);
    let untouched = flush
        .user_api_keys
        .async_get("team_membership:u2:t1", true)
        .await;
    assert!(untouched.is_some());
    database.close().await;
}

#[tokio::test]
async fn redis_pass_commits_as_the_lease_holder() {
    let redis = RedisFixture::start().await.unwrap();
    let database = seeded_database().await;
    let runtime = spend_runtime(Some(redis_cache(&redis).await));
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    queue_spend(&runtime, EntityType::Key, "k1").await;
    runtime
        .daily
        .user
        .add_update(daily_user_row())
        .await
        .unwrap();
    commit_spend(&runtime, &flush, SpendBuffer::Redis, 3)
        .await
        .unwrap();
    assert_eq!(database.text(KEY_SPEND).await.as_deref(), Some("1.5"));
    assert_eq!(database.text(DAILY_USER_SPEND).await.as_deref(), Some("1"));
    let left = runtime.redis_buffer.drain_pipeline().await.unwrap();
    assert!(left.entity.is_none());
    assert!(left.daily_user.is_none());
    assert!(left.window.is_none());
    database.close().await;
}

#[tokio::test]
async fn redis_pass_without_the_lease_leaves_postgres() {
    let redis = RedisFixture::start().await.unwrap();
    let database = seeded_database().await;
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
        .acquire_lock(DB_SPEND_UPDATE_JOB_NAME, None, true)
        .await;
    assert_eq!(held, Some(true));
    let runtime = spend_runtime(Some(cache));
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    queue_spend(&runtime, EntityType::Key, "k1").await;
    commit_spend(&runtime, &flush, SpendBuffer::Redis, 3)
        .await
        .unwrap();
    assert_eq!(database.text(KEY_SPEND).await.as_deref(), Some("1"));
    let published = runtime.redis_buffer.drain_pipeline().await.unwrap();
    let entity = published.entity.unwrap();
    assert_eq!(
        entity.key_list_transactions.get("k1"),
        Some(&SpendAmount(Decimal::new(5, 1)))
    );
    database.close().await;
}

#[rstest]
#[case::redis(SpendBuffer::Redis)]
#[case::memory(SpendBuffer::Memory)]
#[tokio::test]
async fn slot_pass_answers_ok_with_an_empty_slot(#[case] buffer: SpendBuffer) {
    let pass = RuntimeSpendPass {
        runtime: Arc::new(OnceLock::new()),
        buffer,
    };
    pass.commit_spend_updates(3).await.unwrap();
    assert!(pass.runtime.get().is_none());
}

#[rstest]
#[case::redis(SpendBuffer::Redis)]
#[case::memory(SpendBuffer::Memory)]
#[tokio::test]
async fn slot_pass_answers_ok_without_flush_parts(#[case] buffer: SpendBuffer) {
    let runtime = spend_runtime(None);
    queue_spend(&runtime, EntityType::Key, "k1").await;
    let pass = RuntimeSpendPass {
        runtime: installed(&runtime),
        buffer,
    };
    pass.commit_spend_updates(3).await.unwrap();
    let queued = runtime.entity.flush_aggregated_transactions().unwrap();
    assert_eq!(
        queued.key_list_transactions.get("k1"),
        Some(&SpendAmount(Decimal::new(5, 1)))
    );
}

#[rstest]
#[case::redis(SpendBuffer::Redis)]
#[case::memory(SpendBuffer::Memory)]
#[tokio::test]
async fn slot_pass_runs_the_installed_runtime(#[case] buffer: SpendBuffer) {
    let redis = RedisFixture::start().await.unwrap();
    let database = seeded_database().await;
    let cache = match buffer {
        SpendBuffer::Redis => Some(redis_cache(&redis).await),
        SpendBuffer::Memory => None,
    };
    let runtime = spend_runtime(cache);
    let flush = flush_parts(&database.store, Arc::new(NoSpendLogFailureSink));
    runtime.attach_flush(flush).unwrap();
    queue_spend(&runtime, EntityType::Key, "k1").await;
    let pass = RuntimeSpendPass {
        runtime: installed(&runtime),
        buffer,
    };
    pass.commit_spend_updates(3).await.unwrap();
    assert_eq!(database.text(KEY_SPEND).await.as_deref(), Some("1.5"));
    database.close().await;
}

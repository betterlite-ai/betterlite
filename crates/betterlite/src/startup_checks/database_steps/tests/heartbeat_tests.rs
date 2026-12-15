use std::sync::Arc;
use std::time::Duration;

use betterlite_db::database_refresh::handle::{PoolHandle as _, PoolProvider as _, PoolTransport};
use betterlite_db::database_refresh::native::{NativePoolError, NativePoolProvider};
use betterlite_db::worker_heartbeat::HeartbeatDatabase as _;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use super::ConfigDatabase;

const HEARTBEAT_TABLE: &str = r#"CREATE TABLE "LiteLLM_ProxyWorkerHeartbeat" (worker_id TEXT PRIMARY KEY, hostname TEXT NOT NULL, last_heartbeat_at TIMESTAMPTZ NOT NULL)"#;
const LOCK_HEARTBEAT: &str =
    r#"LOCK TABLE "LiteLLM_ProxyWorkerHeartbeat" IN ACCESS EXCLUSIVE MODE"#;

#[tokio::test]
async fn blocked_heartbeat_times_out_and_discards_the_checked_out_client() {
    let database = ConfigDatabase::open(vec![String::from(HEARTBEAT_TABLE)]).await;
    let mut blocker = database.handle.store.session().await.unwrap();
    let tx = blocker.transaction().await.unwrap();
    tx.batch_execute(LOCK_HEARTBEAT).await.unwrap();
    let pool = NativePoolProvider
        .build(
            &database.fixture.options.url,
            Some(&PoolTransport { max_size: Some(1) }),
        )
        .unwrap();
    let error = timeout(
        Duration::from_secs(10),
        pool.upsert("worker-blocked", "host"),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(matches!(error, NativePoolError::Timeout));
    let store = pool.store();
    let ready = timeout(Duration::from_secs(5), async {
        let client = store.session().await.unwrap();
        let row = client.query_one("SELECT 1 AS ready", &[]).await.unwrap();
        row.get::<_, i32>(0)
    })
    .await
    .unwrap();
    assert_eq!(ready, 1);
    tx.rollback().await.unwrap();
    drop(blocker);
    pool.close();
    database.close().await;
}

#[tokio::test]
async fn cancelled_heartbeat_discards_the_checked_out_client() {
    let database = ConfigDatabase::open(vec![String::from(HEARTBEAT_TABLE)]).await;
    let mut blocker = database.handle.store.session().await.unwrap();
    let tx = blocker.transaction().await.unwrap();
    tx.batch_execute(LOCK_HEARTBEAT).await.unwrap();
    let pool = Arc::new(
        NativePoolProvider
            .build(
                &database.fixture.options.url,
                Some(&PoolTransport { max_size: Some(1) }),
            )
            .unwrap(),
    );
    let task_pool = Arc::clone(&pool);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let _outcome = task_pool.upsert("worker-cancelled", "host").await;
    });
    timeout(Duration::from_secs(5), async {
        loop {
            let monitor = database.handle.store.session().await.unwrap();
            let waiting: i64 = monitor
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting > 0 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let store = pool.store();
    let ready = timeout(Duration::from_secs(5), async {
        let client = store.session().await.unwrap();
        let row = client.query_one("SELECT 1 AS ready", &[]).await.unwrap();
        row.get::<_, i32>(0)
    })
    .await
    .unwrap();
    assert_eq!(ready, 1);
    tx.rollback().await.unwrap();
    drop(blocker);
    pool.close();
    database.close().await;
}

use std::sync::Arc;
use std::time::Duration;

use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::worker_heartbeat::SystemWorkerIdentity;
use tokio::task::yield_now;
use tokio::time::{Instant, timeout};

use super::super::shutdown_ports::gateway_buffer;
use super::lifespan_cases::{
    base_config, close_database, lifespan_inputs, open_seeded_database, run_shutdown,
    startup_database_environment,
};
use super::support::{detached_startup, environment_map, provision};
use crate::background_jobs::heartbeat::PostgresHeartbeat;
use crate::background_jobs::ports::WorkerHeartbeat as _;
use crate::lifespan::error::LifespanError;
use crate::lifespan::startup;
use crate::lifespan::tests::handoff_support::{Extra, HandoffSetup, PLAIN, start_handoff};
use crate::scheduled_job_stagger::JobScheduler as _;

#[tokio::test]
async fn production_jobs_schedule_litellms_list() {
    let fixture = provision().await;
    let mut env = startup_database_environment(&fixture);
    env.extend(environment_map(&[
        ("STORE_MODEL_IN_DB", "false"),
        ("LITELLM_KEY_ROTATION_ENABLED", "true"),
        ("LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED", "true"),
    ]));
    let mut inputs = lifespan_inputs(base_config(), env, Arc::new(detached_startup()));
    let started = startup::start(&mut inputs).await.unwrap().started;
    let scheduler = started.stop.scheduler.as_ref().unwrap();
    let jobs = scheduler.lock().await.jobs();
    // The later ROI sync joins this same scheduler after the nine background jobs.
    let (roi, ids): (Vec<_>, Vec<_>) = jobs
        .iter()
        .map(|job| job.id.as_str())
        .partition(|id| *id == "roi_calculator_refresh");
    assert_eq!(roi, ["roi_calculator_refresh"]);
    assert_eq!(
        ids,
        [
            "periodic_reload_job",
            "proxy_worker_heartbeat_job",
            "reload_mcp_servers_job",
            "reload_search_tools_job",
            "reset_budget_job",
            "spend_capture_rate_check_job",
            "update_daily_tag_spend_job",
            "update_gateway_requests_job",
            "update_spend_job",
        ]
    );
    run_shutdown(&inputs, started).await;
    yield_now().await;
    fixture.close_async().await.unwrap();
}

async fn workers(store: &PostgresStore) -> i64 {
    let client = store.session().await.unwrap();
    let query = r#"SELECT COUNT(*) FROM "LiteLLM_ProxyWorkerHeartbeat""#;
    client.query_one(query, &[]).await.unwrap().get(0)
}

#[tokio::test]
async fn production_jobs_keep_one_heartbeat() {
    let fixture = provision().await;
    let mut env = startup_database_environment(&fixture);
    env.extend(environment_map(&[("STORE_MODEL_IN_DB", "true")]));
    let observer = open_seeded_database(&env).await;
    let store = &observer.handle.store;
    assert_eq!(workers(store).await, 0);
    let mut inputs = lifespan_inputs(base_config(), env, Arc::new(detached_startup()));
    let started = startup::start(&mut inputs).await.unwrap().started;
    assert_eq!(workers(store).await, 1);
    let scheduler = Arc::clone(started.stop.scheduler.as_ref().unwrap());
    assert!(
        scheduler
            .lock()
            .await
            .get_job("add_deployment_job")
            .is_some()
    );
    run_shutdown(&inputs, started).await;
    assert!(
        scheduler
            .lock()
            .await
            .get_job("add_deployment_job")
            .is_none()
    );
    drop(scheduler);
    assert_eq!(workers(store).await, 0);
    close_database(observer).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn production_jobs_roll_back_the_first_beat_on_registration_error() {
    let fixture = provision().await;
    let mut env = startup_database_environment(&fixture);
    let observer = open_seeded_database(&env).await;
    env.extend(environment_map(&[(
        "PROXY_CONFIG_RELOAD_INTERVAL_SECONDS",
        "invalid",
    )]));
    let mut inputs = lifespan_inputs(base_config(), env, Arc::new(detached_startup()));
    let slot = inputs.startup.spend_runtime();
    let Err(LifespanError::Step(error)) = startup::start(&mut inputs).await else {
        panic!("the reload interval must fail registration");
    };
    assert_eq!(error.step, "register_jobs");
    assert_eq!(workers(&observer.handle.store).await, 0);
    assert!(!slot.get().unwrap().monitor.is_running());
    close_database(observer).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn production_jobs_share_only_enabled_transaction_buffers() {
    let source = "general_settings:\n  master_key: sk-test\n  use_redis_transaction_buffer: true\n";
    let setup = HandoffSetup {
        config: source,
        extras: &[Extra::Buffer],
        environment: &[("MAX_REDIS_BUFFER_DEQUEUE_COUNT", "37")],
    };
    let enabled = start_handoff(setup).await;
    let started = enabled.started();
    let runtime = started.spend_runtime.get().unwrap();
    let redis = started.buffer_redis.as_deref();
    assert_eq!(gateway_buffer(runtime, redis).unwrap().dequeue_count, 37);
    assert!(gateway_buffer(runtime, None).is_none());
    let disabled = start_handoff(PLAIN).await;
    let other = disabled.started().spend_runtime.get().unwrap();
    assert!(gateway_buffer(other, redis).is_none());
    disabled.stop().await;
    enabled.stop().await;
}

const LOCK_WRITES: &str = r#"LOCK TABLE "LiteLLM_ProxyWorkerHeartbeat" IN SHARE MODE"#;

#[tokio::test]
async fn production_jobs_bound_start_and_stop_with_heartbeat_writes_locked() {
    let fixture = provision().await;
    let env = startup_database_environment(&fixture);
    let observer = open_seeded_database(&env).await;
    let mut blocker = observer.handle.store.session().await.unwrap();
    let lock = blocker.transaction().await.unwrap();
    lock.batch_execute(LOCK_WRITES).await.unwrap();
    let mut inputs = lifespan_inputs(base_config(), env, Arc::new(detached_startup()));
    let start = Instant::now();
    let started = timeout(Duration::from_secs(10), startup::start(&mut inputs))
        .await
        .unwrap()
        .unwrap()
        .started;
    assert!(start.elapsed() >= Duration::from_secs(5));
    assert_eq!(workers(&observer.handle.store).await, 0);
    let stop = Instant::now();
    timeout(Duration::from_secs(10), run_shutdown(&inputs, started))
        .await
        .unwrap();
    assert!(stop.elapsed() >= Duration::from_secs(5));
    lock.rollback().await.unwrap();
    drop(blocker);
    close_database(observer).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn production_jobs_discard_a_blocked_heartbeat_and_bound_pool_waits() {
    let fixture = provision().await;
    let env = startup_database_environment(&fixture);
    let observer = open_seeded_database(&env).await;
    let heartbeat =
        PostgresHeartbeat::new(observer.handle.clone(), None, &SystemWorkerIdentity).unwrap();
    let pool = observer.handle.store.pool.as_ref().unwrap();
    pool.resize(2);
    let mut blocker = observer.handle.store.session().await.unwrap();
    let lock = blocker.transaction().await.unwrap();
    lock.batch_execute(LOCK_WRITES).await.unwrap();
    timeout(Duration::from_secs(8), heartbeat.beat())
        .await
        .unwrap();
    assert_eq!(pool.status().size, 1);
    pool.resize(1);
    let waiting = Instant::now();
    timeout(Duration::from_secs(8), heartbeat.deregister())
        .await
        .unwrap();
    assert!(waiting.elapsed() >= Duration::from_secs(5));
    lock.rollback().await.unwrap();
    drop(blocker);
    drop(heartbeat);
    close_database(observer).await;
    fixture.close_async().await.unwrap();
}

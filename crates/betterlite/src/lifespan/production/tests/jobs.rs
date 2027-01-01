use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::worker_heartbeat::SystemWorkerIdentity;
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{TimeZone as _, Utc};
use deadpool_postgres::{Client, Transaction};
use futures_util::future::{Either, join, select};
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::{JoinSet, yield_now};
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::super::shutdown_ports::gateway_buffer;
use super::lifespan_cases::{
    base_config, close_database, lifespan_inputs, open_seeded_database, run_shutdown,
    startup_database_environment,
};
use super::support::{
    capture_logs, detached_startup, environment_map, execute_sql, load_config, provision,
    set_general_settings,
};
use crate::background_jobs::heartbeat::{IO_LIMIT, PostgresHeartbeat};
use crate::background_jobs::ports::WorkerHeartbeat as _;
use crate::lifespan::LifespanInputs;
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

const DELAY_HEARTBEAT_INSERT: &str = r#"
    CREATE SEQUENCE heartbeat_inserts;
    CREATE SEQUENCE heartbeat_deletes;
    CREATE FUNCTION delay_heartbeat_insert() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        PERFORM nextval('heartbeat_inserts');
        PERFORM pg_advisory_xact_lock(7813);
        RETURN NEW;
    END; $$;
    CREATE FUNCTION record_heartbeat_delete() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        PERFORM nextval('heartbeat_deletes');
        RETURN NULL;
    END; $$;
    CREATE TRIGGER delay_heartbeat BEFORE INSERT ON "LiteLLM_ProxyWorkerHeartbeat"
        FOR EACH ROW EXECUTE FUNCTION delay_heartbeat_insert();
    CREATE TRIGGER record_heartbeat_delete AFTER DELETE ON "LiteLLM_ProxyWorkerHeartbeat"
        FOR EACH STATEMENT EXECUTE FUNCTION record_heartbeat_delete();
"#;

async fn assert_no_late_heartbeat(store: &PostgresStore, blocker: &Client, gate: &str) {
    // Reacquiring the lock waits for the blocked insert transaction to finish.
    timeout(Duration::from_secs(8), blocker.batch_execute(gate))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(workers(store).await, 0);
}

#[tokio::test]
async fn production_jobs_discard_delayed_insert_on_startup_rollback() {
    let fixture = provision().await;
    let mut env = startup_database_environment(&fixture);
    let observer = open_seeded_database(&env).await;
    let store = &observer.handle.store;
    let mut blocker = store.session().await.unwrap();
    blocker.batch_execute(DELAY_HEARTBEAT_INSERT).await.unwrap();
    let gate = "SELECT pg_advisory_xact_lock(7813)";
    let held = blocker.transaction().await.unwrap();
    held.batch_execute(gate).await.unwrap();
    env.extend(environment_map(&[(
        "PROXY_CONFIG_RELOAD_INTERVAL_SECONDS",
        "invalid",
    )]));
    let mut inputs = lifespan_inputs(base_config(), env, Arc::new(detached_startup()));
    let result = timeout(Duration::from_secs(15), startup::start(&mut inputs))
        .await
        .unwrap();
    let Err(LifespanError::Step(error)) = result else {
        panic!("the reload interval must fail registration");
    };
    assert_eq!(error.step, "register_jobs");
    let attempts = "SELECT (SELECT is_called FROM heartbeat_inserts) AND (SELECT is_called FROM heartbeat_deletes)";
    assert!(
        held.query_one(attempts, &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    held.rollback().await.unwrap();
    assert_no_late_heartbeat(store, &blocker, gate).await;
    drop(blocker);
    close_database(observer).await;
    fixture.close_async().await.unwrap();
}

const DELAY_HEARTBEAT_COMMIT: &str = r#"
    CREATE SEQUENCE heartbeat_deletes;
    CREATE SEQUENCE heartbeat_rows_deleted;
    CREATE FUNCTION delay_heartbeat_commit() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        PERFORM pg_advisory_xact_lock(7814, 0);
        RETURN NEW;
    END; $$;
    CREATE FUNCTION record_heartbeat_commit_cleanup() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        IF EXISTS (SELECT FROM removed_heartbeats) THEN
            PERFORM nextval('heartbeat_rows_deleted');
        END IF;
        PERFORM nextval('heartbeat_deletes');
        RETURN NULL;
    END; $$;
    CREATE CONSTRAINT TRIGGER delay_heartbeat AFTER INSERT ON "LiteLLM_ProxyWorkerHeartbeat"
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION delay_heartbeat_commit();
    CREATE TRIGGER record_heartbeat_delete AFTER DELETE ON "LiteLLM_ProxyWorkerHeartbeat"
        REFERENCING OLD TABLE AS removed_heartbeats
        FOR EACH STATEMENT EXECUTE FUNCTION record_heartbeat_commit_cleanup();
"#;

const ROLLBACK_REACHED: &str = "
    SELECT EXISTS (
        SELECT FROM pg_locks
        WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1
          AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
    )";

async fn release_trigger(held: Transaction<'_>, delay: Duration) {
    // The trigger waits on a two-key lock, so only deregistration waits on the single-key lock.
    while !held
        .query_one(ROLLBACK_REACHED, &[])
        .await
        .unwrap()
        .get::<_, bool>(0)
    {
        sleep(Duration::from_millis(10)).await;
    }
    sleep(delay).await;
    held.rollback().await.unwrap();
}

#[rstest]
#[case::during_deregistration(Duration::ZERO)]
#[case::past_deregistration_deadline(Duration::from_secs(12))]
#[tokio::test]
async fn production_jobs_wait_for_delayed_heartbeat_commit_on_rollback(#[case] delay: Duration) {
    let fixture = provision().await;
    let mut env = startup_database_environment(&fixture);
    let observer = open_seeded_database(&env).await;
    let store = &observer.handle.store;
    let mut blocker = store.session().await.unwrap();
    blocker.batch_execute(DELAY_HEARTBEAT_COMMIT).await.unwrap();
    let held = blocker.transaction().await.unwrap();
    let gate = "SELECT pg_advisory_xact_lock(7814, 0)";
    held.batch_execute(gate).await.unwrap();
    env.extend(environment_map(&[(
        "PROXY_CONFIG_RELOAD_INTERVAL_SECONDS",
        "invalid",
    )]));
    let mut inputs = lifespan_inputs(base_config(), env, Arc::new(detached_startup()));
    let release = release_trigger(held, delay);
    let (result, ()) = timeout(
        Duration::from_secs(25),
        join(startup::start(&mut inputs), release),
    )
    .await
    .unwrap();
    let Err(LifespanError::Step(error)) = result else {
        panic!("the reload interval must fail registration");
    };
    assert_eq!(error.step, "register_jobs");
    assert_no_late_heartbeat(store, &blocker, gate).await;
    let cleanup = "SELECT (SELECT is_called FROM heartbeat_deletes),
                          (SELECT is_called FROM heartbeat_rows_deleted)";
    let recorded = blocker.query_one(cleanup, &[]).await.unwrap();
    assert!(recorded.get::<_, bool>(0));
    assert!(!recorded.get::<_, bool>(1));
    drop(blocker);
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
const LIFECYCLE_LIMIT: Duration = IO_LIMIT.saturating_mul(8);
const BLOCKED_WRITE: &str = r#"
    SELECT EXISTS (
        SELECT FROM pg_locks AS locks JOIN pg_stat_activity AS activity USING (pid)
        WHERE activity.datname = current_database() AND activity.state = 'active'
          AND locks.relation = '"LiteLLM_ProxyWorkerHeartbeat"'::regclass
          AND locks.mode = 'RowExclusiveLock' AND NOT locks.granted
          AND starts_with(activity.query, $1)
    )"#;

async fn wait_for_write(store: &PostgresStore, operation: &str) {
    // The lock holder's transaction would reuse the first pg_stat_activity snapshot.
    let session = store.session().await.unwrap();
    let query = session.prepare_cached(BLOCKED_WRITE).await.unwrap();
    while !session
        .query_one(&query, &[&operation])
        .await
        .unwrap()
        .get::<_, bool>(0)
    {
        yield_now().await;
    }
}

async fn check_locked_write<F>(
    store: &PostgresStore,
    operation: &str,
    expected: &str,
    lifecycle: F,
) -> F::Output
where
    F: Future,
{
    let waiting = pin!(wait_for_write(store, operation));
    let start = Instant::now();
    let Either::Left(((), mut phase)) =
        timeout(LIFECYCLE_LIMIT, select(waiting, Box::pin(lifecycle)))
            .await
            .unwrap_or_else(|_| panic!("never observed a blocked heartbeat {operation}"))
    else {
        panic!("lifecycle finished before heartbeat {operation} blocked");
    };

    let report_limit = IO_LIMIT.saturating_add(IO_LIMIT.checked_div(2).unwrap());
    let deadline = Instant::now().checked_add(report_limit).unwrap();
    let (logs, guard) = capture_logs();
    // The same poll can log the timeout and finish the lifecycle.
    let report = poll_fn(|context| {
        let progress = phase.as_mut().poll(context);
        if logs.contents().contains(expected) {
            Poll::Ready(progress)
        } else {
            assert!(progress.is_pending(), "missing {expected}");
            Poll::Pending
        }
    });
    let outcome = timeout_at(deadline, report)
        .await
        .unwrap_or_else(|_| panic!("missing {expected} after {report_limit:?}"));
    drop(guard);
    assert!(start.elapsed() >= IO_LIMIT, "early {operation} timeout");
    match outcome {
        Poll::Ready(output) => output,
        Poll::Pending => timeout(LIFECYCLE_LIMIT, phase)
            .await
            .unwrap_or_else(|_| panic!("lifecycle stalled after heartbeat {operation}")),
    }
}

#[tokio::test]
async fn production_jobs_bound_start_and_stop_with_heartbeat_writes_locked() {
    let fixture = provision().await;
    let env = startup_database_environment(&fixture);
    let observer = open_seeded_database(&env).await;
    let store = &observer.handle.store;
    let mut blocker = store.session().await.unwrap();
    let lock = blocker.transaction().await.unwrap();
    lock.batch_execute(LOCK_WRITES).await.unwrap();
    let mut inputs = lifespan_inputs(base_config(), env, Arc::new(detached_startup()));
    let started = check_locked_write(
        store,
        "INSERT",
        "Proxy worker heartbeat write failed: deadline has elapsed",
        startup::start(&mut inputs),
    )
    .await
    .unwrap()
    .started;
    assert_eq!(workers(store).await, 0);
    check_locked_write(
        store,
        "DELETE",
        "Proxy worker heartbeat deregister failed: deadline has elapsed",
        run_shutdown(&inputs, started),
    )
    .await;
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

#[tokio::test]
async fn production_jobs_commit_the_beat_even_when_pruning_is_blocked() {
    let fixture = provision().await;
    let observer = open_seeded_database(&startup_database_environment(&fixture)).await;
    let store = &observer.handle.store;
    let seed = r#"INSERT INTO "LiteLLM_ProxyWorkerHeartbeat" (worker_id, hostname, last_heartbeat_at)
        VALUES ('stale', 'old', NOW() - INTERVAL '2 hours')"#;
    execute_sql(store, seed, &[]).await;
    let mut blocker = store.session().await.unwrap();
    let lock = blocker.transaction().await.unwrap();
    let stale = r#"SELECT worker_id FROM "LiteLLM_ProxyWorkerHeartbeat" WHERE worker_id = 'stale' FOR UPDATE"#;
    lock.query_one(stale, &[]).await.unwrap();
    let heartbeat = PostgresHeartbeat::new(
        observer.handle.clone(),
        Some("healthy"),
        &SystemWorkerIdentity,
    )
    .unwrap();
    let start = Instant::now();
    timeout(Duration::from_secs(8), heartbeat.beat())
        .await
        .unwrap();
    assert!(start.elapsed() >= Duration::from_secs(5));
    assert_eq!(workers(store).await, 2);
    lock.rollback().await.unwrap();
    drop(blocker);
    heartbeat.beat().await;
    assert_eq!(workers(store).await, 1);
    heartbeat.deregister().await;
    assert_eq!(workers(store).await, 0);
    drop(heartbeat);
    close_database(observer).await;
    fixture.close_async().await.unwrap();
}

const DATABASE_MODE: &[(&str, &str)] = &[("STORE_MODEL_IN_DB", "true")];
const MASTER: &str = "general_settings:\n  master_key: sk-test\n";
const INSERT_ENV: &str = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES ('environment_variables', $1::text::jsonb)"#;

async fn stored_inputs(
    fixture: &PostgresFixture,
    yaml: &str,
    general: &str,
    variables: &str,
) -> LifespanInputs {
    let mut env = startup_database_environment(fixture);
    env.extend(environment_map(DATABASE_MODE));
    let opened = open_seeded_database(&env).await;
    set_general_settings(&opened.handle.store, general).await;
    execute_sql(&opened.handle.store, INSERT_ENV, &[&variables]).await;
    close_database(opened).await;
    let config = load_config(yaml, DATABASE_MODE);
    lifespan_inputs(config, env, Arc::new(detached_startup()))
}

#[rstest]
#[case::disabled(MASTER, "true", false)]
#[case::enabled(MASTER, "false", true)]
#[case::file_owns_refresh(
    "general_settings:\n  master_key: sk-test\n  disable_model_info_refresh: false\n",
    "true",
    true
)]
#[tokio::test]
async fn production_jobs_apply_database_retention_ptu_and_refresh_on_first_sync(
    #[case] yaml: &str,
    #[case] disabled: &str,
    #[case] refresh: bool,
) {
    let fixture = provision().await;
    let row = format!(
        r#"{{"maximum_spend_logs_retention_period":"7d","disable_model_info_refresh":{disabled}}}"#
    );
    let variables = r#"{"LITELLM_ENABLE_PTU_COST_ATTRIBUTION":"true"}"#;
    let mut inputs = stored_inputs(&fixture, yaml, &row, variables).await;
    let started = startup::start(&mut inputs).await.unwrap().started;
    let scheduler = started.stop.scheduler.as_ref().unwrap().lock().await;
    assert!(scheduler.get_job("spend_log_cleanup_job").is_some());
    assert!(scheduler.get_job("ptu_flat_cost_rollup_job").is_some());
    assert_eq!(scheduler.get_job("refresh_model_info").is_some(), refresh);
    drop(scheduler);
    run_shutdown(&inputs, started).await;
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::capture(r#"{"spend_capture_rate_check":{"threshold":2}}"#)]
#[case::slack(r#"{"alerting":["slack"],"spend_report_frequency":"0d"}"#)]
#[tokio::test]
async fn production_jobs_validate_the_first_database_settings(#[case] general: &str) {
    let fixture = provision().await;
    let mut inputs = stored_inputs(&fixture, MASTER, general, "{}").await;
    let Err(LifespanError::Step(error)) = startup::start(&mut inputs).await else {
        panic!("invalid database settings must fail registration");
    };
    assert_eq!(error.step, "register_jobs");
    fixture.close_async().await.unwrap();
}

const UNSTAGGERED: &str =
    "general_settings:\n  master_key: sk-test\n  scheduled_job_stagger:\n    enabled: false\n";
const DB_FALLBACK_HOUR: &str = r#","PROMETHEUS_FALLBACK_STATS_SEND_TIME_HOURS":"15""#;
const YAML_FALLBACK_HOUR: &str = "  alerting: [slack]\nenvironment_variables:\n  PROMETHEUS_FALLBACK_STATS_SEND_TIME_HOURS: \"15\"\n";

#[rstest]
#[case::database_slack("", r#"{"alerting":["slack"]}"#, DB_FALLBACK_HOUR, &[], 17)]
#[case::yaml_slack("  alerting: [slack]\n", "{}", DB_FALLBACK_HOUR, &[], 17)]
#[case::yaml_hour(YAML_FALLBACK_HOUR, "{}", "", &[], 17)]
#[case::process_hour(
    YAML_FALLBACK_HOUR,
    "{}",
    DB_FALLBACK_HOUR,
    &[("PROMETHEUS_FALLBACK_STATS_SEND_TIME_HOURS", "11")],
    19
)]
#[tokio::test]
async fn production_jobs_query_and_schedule_fallbacks_with_database_prometheus(
    #[case] yaml_extra: &str,
    #[case] general: &str,
    #[case] db_hour: &str,
    #[case] initial: &[(&str, &str)],
    #[case] utc_hour: u32,
) {
    let fixture = provision().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let queries = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&queries);
    let app = Router::new().route(
        "/api/v1/query",
        get(move || async move {
            seen.fetch_add(1, Ordering::SeqCst);
            r#"{"data":{"result":[]}}"#
        }),
    );
    let mut server = JoinSet::new();
    server.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let variables = format!(r#"{{"PROMETHEUS_URL":"http://{address}"{db_hour}}}"#);
    let yaml = format!("{UNSTAGGERED}{yaml_extra}");
    let mut inputs = stored_inputs(&fixture, &yaml, general, &variables).await;
    inputs.environment.extend(environment_map(initial));
    let started = startup::start(&mut inputs).await.unwrap().started;
    assert_eq!(queries.load(Ordering::SeqCst), 2);
    let scheduler = started.stop.scheduler.as_ref().unwrap().lock().await;
    let job = scheduler.get_job("prometheus_fallback_stats_job").unwrap();
    let midnight = Utc.with_ymd_and_hms(2026, 1, 15, 0, 0, 0).unwrap();
    let expected = Utc.with_ymd_and_hms(2026, 1, 15, utc_hour, 0, 0).unwrap();
    assert_eq!(job.trigger.next_fire_time(None, midnight), Some(expected));
    drop(scheduler);
    run_shutdown(&inputs, started).await;
    server.shutdown().await;
    fixture.close_async().await.unwrap();
}

const DB_EXPORT_LIMITS: &str =
    r#"{"CLOUDZERO_EXPORT_INTERVAL_MINUTES":"13","CLOUDZERO_MAX_FETCHED_DATA_RECORDS":"invalid"}"#;

#[rstest]
#[case::defaults(MASTER, DB_EXPORT_LIMITS, &[], 3600)]
#[case::configured(MASTER, DB_EXPORT_LIMITS, &[("CLOUDZERO_EXPORT_INTERVAL_MINUTES", "17"), ("CLOUDZERO_MAX_FETCHED_DATA_RECORDS", "128")], 1020)]
#[case::yaml(
    "general_settings:\n  master_key: sk-test\nenvironment_variables:\n  CLOUDZERO_EXPORT_INTERVAL_MINUTES: \"13\"\n  CLOUDZERO_MAX_FETCHED_DATA_RECORDS: invalid\n",
    "{}",
    &[],
    3600
)]
#[tokio::test]
async fn production_jobs_keep_startup_export_limits_for_database_callbacks(
    #[case] yaml: &str,
    #[case] variables: &str,
    #[case] initial: &[(&str, &str)],
    #[case] seconds: u32,
) {
    let fixture = provision().await;
    let mut inputs = stored_inputs(&fixture, yaml, "{}", variables).await;
    inputs.environment.extend(environment_map(initial));
    let opened = open_seeded_database(&inputs.environment).await;
    let exports = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
        ('litellm_settings', '{"callbacks":["cloudzero"]}'),
        ('vantage_settings', '{}')"#;
    execute_sql(&opened.handle.store, exports, &[]).await;
    close_database(opened).await;
    let started = startup::start(&mut inputs).await.unwrap().started;
    let scheduler = started.stop.scheduler.as_ref().unwrap().lock().await;
    let job = scheduler.get_job("cloudzero_export_usage_data").unwrap();
    assert_eq!(job.period_seconds, Some(seconds));
    assert!(scheduler.get_job("vantage_export_usage_data").is_some());
    assert_eq!(started.vantage_loggers.snapshot().len(), 1);
    drop(scheduler);
    run_shutdown(&inputs, started).await;
    fixture.close_async().await.unwrap();
}

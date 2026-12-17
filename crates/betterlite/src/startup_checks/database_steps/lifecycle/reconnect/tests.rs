#![cfg(test)]

use crate::startup_checks::database_steps::lifecycle::postgres::{
    PostgresLifecycle, ServingPoolGeneration,
};
use betterlite_db::auth_reconnect::clock::{ReconnectClock, SystemClock};
use betterlite_db::auth_reconnect::probe::writer_is_read_only;
use betterlite_db::auth_reconnect::serving::{ReaderRecreate, ServingReconnect};
use betterlite_db::auth_reconnect::settings::ReconnectSettings;
use betterlite_db::database_faults::reconnect::DbReconnect as _;
use betterlite_db::database_refresh::native_recreate::NativePoolRecreate as _;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_ops::database_startup::credentials::MintedCredentials;
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::database_startup::reader::NativePools;
use betterlite_server_ops::database_startup::refresh::{
    CredentialRefresh, PoolCredentials as _, PoolSide,
};
use betterlite_server_ops::database_startup::state::DatabaseState;
use deadpool_postgres::Client;
use secrecy::SecretString;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::time::Instant;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use betterlite_db::db_lifecycle::LifecycleDatabase as _;
use betterlite_db::db_lifecycle::ProxyStateSink as _;
use betterlite_db::db_lifecycle::read_only::ReconnectControl as _;

use super::super::start_watchdog;
use super::ReaderRefresh;
use crate::proxy_state::{ProxyState, ProxyStateVariable};
use crate::startup_checks::database_steps::open::finish;
use crate::startup_checks::database_steps::tests::support::capture_logs;
use crate::startup_checks::database_steps::tests::{
    ConfigDatabase, CountingRefresh, lifecycle_inputs, load_config, serving_reconnect,
};

#[tokio::test]
async fn reconnect_and_force_recreate_succeed_with_a_writable_database() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = recovery(&database);
    let session = database.handle.store.session().await.unwrap();
    session
        .batch_execute("SET default_transaction_read_only = on")
        .await
        .unwrap();
    let poisoned = backend_pid(&session).await;
    drop(session);
    let pool = database.handle.store.pool.as_ref().unwrap();
    assert!(writer_is_read_only(pool).await.unwrap());
    let unavailable = &database.handle.availability.writer_unavailable;
    unavailable.store(true, Ordering::Relaxed);
    assert!(reconnect.reconnect("probe", None).await);
    assert!(!unavailable.load(Ordering::Relaxed));
    assert!(!writer_is_read_only(pool).await.unwrap());
    let fresh = database.handle.store.session().await.unwrap();
    let repaired = backend_pid(&fresh).await;
    assert_ne!(poisoned, repaired);
    drop(fresh);
    assert!(
        !reconnect
            .force_recreate("read-only during cooldown", None)
            .await
    );
    let unchanged = database.handle.store.session().await.unwrap();
    assert_eq!(backend_pid(&unchanged).await, repaired);
    drop(unchanged);
    let fresh_policy = recovery(&database);
    assert!(fresh_policy.force_recreate("probe", None).await);

    let forced = database.handle.store.session().await.unwrap();
    let replaced = backend_pid(&forced).await;
    assert_ne!(repaired, replaced);
    drop(forced);
    database.close().await;

    assert!(!reconnect.reconnect("closed", None).await);

    assert!(!reconnect.force_recreate("closed", None).await);
}

#[test]
fn proxy_state_sink_publishes_spend_row_count() {
    let state = ProxyState::default();
    state.set_spend_logs_row_count(42);

    assert_eq!(
        state.get_proxy_state_variable(ProxyStateVariable::SpendLogsRowCount),
        42
    );
}

fn engine(database: &ConfigDatabase) -> PostgresLifecycle {
    PostgresLifecycle {
        availability: Arc::clone(&database.handle.availability),
        generation: None,
        cancel: CancellationToken::new(),
        reader: None,
        reader_generation: None,
        probe_timeout: Duration::from_secs(5),
        store: Arc::clone(&database.handle.store),
    }
}

fn reconnect_settings() -> ReconnectSettings {
    ReconnectSettings {
        cooldown: Duration::from_secs(60),
        escalation_threshold: 1,
        watchdog_timeout: Duration::from_secs(5),
        auth_timeout: Duration::from_secs(2),
        auth_lock_timeout: Duration::from_millis(100),
    }
}

fn reconnect_over(
    database: &ConfigDatabase,
    clock: Arc<dyn ReconnectClock>,
    reader: Option<Arc<dyn ReaderRecreate>>,
) -> Arc<ServingReconnect> {
    let availability = &database.handle.availability;
    serving_reconnect(
        &database.serving,
        availability,
        reconnect_settings(),
        clock,
        reader,
    )
}

fn recovery(database: &ConfigDatabase) -> Arc<ServingReconnect> {
    reconnect_over(database, Arc::new(SystemClock), None)
}

// the writer lifecycle with the replica pool as its probed reader
fn replica_engine(database: &ConfigDatabase, replica: &ConfigDatabase) -> PostgresLifecycle {
    PostgresLifecycle {
        reader: Some(Arc::clone(&replica.handle.store)),
        reader_generation: Some(Arc::new(ServingPoolGeneration {
            pool: Arc::clone(&replica.serving),
        })),
        ..engine(database)
    }
}

fn replica_reader(replica: &ConfigDatabase, url: SecretString) -> Arc<dyn ReaderRecreate> {
    let side = PoolSide::Reader { iam_endpoint: None };
    let refresh =
        MintedCredentials::without_tokens().refresh(Arc::clone(&replica.serving), url, side);
    Arc::new(ReaderRefresh { refresh })
}

#[tokio::test]
async fn force_recreate_retires_a_session_held_across_it() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = recovery(&database);
    let held = database.handle.store.session().await.unwrap();
    held.batch_execute("SET default_transaction_read_only = on")
        .await
        .unwrap();
    let held_pid = backend_pid(&held).await;
    let unavailable = &database.handle.availability.writer_unavailable;
    unavailable.store(true, Ordering::SeqCst);
    assert!(
        reconnect
            .force_recreate("held read-only session", None)
            .await
    );
    assert_eq!(database.serving.observe().generation, 1);
    assert!(!unavailable.load(Ordering::SeqCst));
    drop(held);
    assert_fresh_writable_session(&database.handle.store, held_pid).await;
    assert_fresh_writable_session(&database.handle.store, held_pid).await;
    assert_fresh_writable_session(&database.handle.store, held_pid).await;
    database.close().await;
}

async fn assert_fresh_writable_session(store: &PostgresStore, held_pid: i32) {
    let session = store.session().await.unwrap();
    let pid = backend_pid(&session).await;
    assert_ne!(pid, held_pid);
    let read_only: String = session
        .query_one("SHOW transaction_read_only", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(read_only, "off");
    drop(session);
}

// the test recreates the writer while force_recreate waits on the gate, so its own recreate finds a newer generation
async fn force_recreate_after_a_concurrent_recreate(
    database: &ConfigDatabase,
    reconnect: Arc<ServingReconnect>,
) -> bool {
    let hold = database
        .serving
        .acquire_recreate_gate(None)
        .await
        .expect("the recreate gate is free");
    let mut waiting = JoinSet::new();
    waiting.spawn(async move { reconnect.force_recreate("concurrent", None).await });
    let Err(_elapsed) = timeout(Duration::from_millis(100), waiting.join_next()).await else {
        panic!("the recreate gate should still be held");
    };
    assert!(database.serving.recreate_locked(None).await.unwrap());
    assert_eq!(database.serving.observe().generation, 1);
    drop(hold);
    waiting
        .join_next()
        .await
        .expect("the waiting task stays in the set")
        .expect("the waiting task does not panic")
}

#[tokio::test]
async fn force_recreate_declines_after_a_concurrent_recreate() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = recovery(&database);
    assert!(!force_recreate_after_a_concurrent_recreate(&database, reconnect).await);
    assert_eq!(database.serving.observe().generation, 1);
    database.close().await;
}

#[tokio::test]
async fn force_recreate_recreates_the_reader_after_the_writer() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let replica = ConfigDatabase::open(Vec::new()).await;
    let reader = replica_reader(&replica, replica.url.clone());
    let reconnect = reconnect_over(&database, Arc::new(SystemClock), Some(reader));
    assert!(reconnect.force_recreate("probe", None).await);
    assert_eq!(database.serving.observe().generation, 1);
    assert_eq!(replica.serving.observe().generation, 1);
    let reader_unavailable = &database.handle.availability.reader_unavailable;
    assert!(!reader_unavailable.load(Ordering::SeqCst));
    database.close().await;
    replica.close().await;
}

#[tokio::test]
async fn failed_reader_recreate_routes_reads_to_the_writer() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let replica = ConfigDatabase::open(Vec::new()).await;
    let refused =
        SecretString::from("postgres://postgres:postgres@127.0.0.1:1/postgres?sslmode=disable");
    let lifecycle = replica_engine(&database, &replica);
    let reader = replica_reader(&replica, refused);
    let reconnect = reconnect_over(&database, Arc::new(SystemClock), Some(reader));
    assert!(Arc::ptr_eq(
        &lifecycle.probe_target().store,
        &replica.handle.store
    ));
    let (logs, _guard) = capture_logs();
    assert!(reconnect.force_recreate("probe", None).await);
    assert_eq!(database.serving.observe().generation, 1);
    assert_eq!(replica.serving.observe().generation, 0);
    let reader_unavailable = &database.handle.availability.reader_unavailable;
    assert!(reader_unavailable.load(Ordering::SeqCst));
    assert!(Arc::ptr_eq(
        &lifecycle.probe_target().store,
        &database.handle.store
    ));
    assert!(
        logs.contents()
            .contains("Failed to recreate reader Prisma client")
    );
    database.close().await;
    replica.close().await;
}

#[tokio::test]
async fn declined_writer_recreate_leaves_the_reader() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let replica = ConfigDatabase::open(Vec::new()).await;
    let counting = Arc::new(CountingRefresh::default());
    let refresh: Arc<dyn CredentialRefresh> = Arc::<CountingRefresh>::clone(&counting);
    let reader: Arc<dyn ReaderRecreate> = Arc::new(ReaderRefresh { refresh });
    let reconnect = reconnect_over(&database, Arc::new(SystemClock), Some(reader));
    assert!(!force_recreate_after_a_concurrent_recreate(&database, reconnect).await);
    assert_eq!(counting.recreates.load(Ordering::SeqCst), 0);
    assert_eq!(replica.serving.observe().generation, 0);
    database.close().await;
    replica.close().await;
}

struct TestClock {
    now: Mutex<Instant>,
}

impl TestClock {
    fn start() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(Instant::now()),
        })
    }

    fn advance(&self, elapsed: Duration) {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        let advanced = now
            .checked_add(elapsed)
            .expect("the test clock never overflows");
        *now = advanced;
    }
}

impl ReconnectClock for TestClock {
    fn now(&self) -> Instant {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[tokio::test]
async fn read_only_cooldown_follows_the_lifecycle_clock() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let config = load_config("", &[("PRISMA_RECONNECT_COOLDOWN_SECONDS", "5")]);
    let lifecycle = engine(&database);
    let clock = TestClock::start();
    let clock_trait: Arc<dyn ReconnectClock> = Arc::<TestClock>::clone(&clock);
    let settings = config.sections.auth_reconnect;
    let availability = &database.handle.availability;
    let shared = Arc::clone(&clock_trait);
    let reconnect = serving_reconnect(&database.serving, availability, settings, shared, None);
    let watchdog = start_watchdog(&config, &lifecycle, clock_trait, reconnect);
    assert!(watchdog.read_only.recreate("first", None).await);
    assert_eq!(database.serving.observe().generation, 1);
    assert_eq!(watchdog.read_only.state.lock().unwrap().streak, 1);
    clock.advance(Duration::from_secs(4));
    assert!(!watchdog.read_only.recreate("inside cooldown", None).await);
    assert_eq!(database.serving.observe().generation, 1);
    clock.advance(Duration::from_secs(6).saturating_add(Duration::from_millis(1)));
    assert!(watchdog.read_only.recreate("after cooldown", None).await);
    assert_eq!(database.serving.observe().generation, 2);
    assert_eq!(watchdog.read_only.state.lock().unwrap().streak, 2);
    drop(watchdog);
    drop(lifecycle);
    database.close().await;
}

#[tokio::test]
async fn repeated_watchdog_failures_respect_cooldown_and_escalate() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let clock = TestClock::start();
    let reconnect = reconnect_over(&database, Arc::<TestClock>::clone(&clock), None);
    database.close().await;
    assert!(!reconnect.reconnect("first", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
    assert!(!reconnect.reconnect("second", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
    assert!(!reconnect.policy.snapshot().engine_dead);
    assert!(!reconnect.force_recreate("forced", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
    assert!(!reconnect.policy.snapshot().engine_dead);
    clock.advance(Duration::from_secs(61));
    assert!(!reconnect.force_recreate("read-only", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 2);
    assert!(reconnect.policy.snapshot().engine_dead);
}

fn running_over(database: &ConfigDatabase) -> Running {
    Running {
        state: DatabaseState { configured: true },
        startup: None,
        heartbeat: None,
        refresh: None,
        pool: Some(NativePools {
            writer: Arc::clone(&database.serving),
            reader: None,
        }),
    }
}

#[tokio::test]
async fn watchdog_and_handle_share_one_reconnect() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let config = load_config("", &[("PRISMA_HEALTH_WATCHDOG_ENABLED", "false")]);
    let clock = TestClock::start();
    let mut inputs = lifecycle_inputs();
    inputs.clock = Arc::<TestClock>::clone(&clock);
    inputs.health_check_disabled = true;
    let running = running_over(&database);
    let url = Some(database.url.clone());
    let opened = finish(&config, inputs, running, database.handle.clone(), url)
        .await
        .unwrap();
    let shared = opened.handle.reconnect.as_ref().unwrap();
    let watchdog = &opened.lifecycle.watchdog.reconnect;
    assert!(Arc::ptr_eq(shared, watchdog));
    let mut client = Arc::clone(shared);
    let retried = client.attempt_db_reconnect("handle read", 10.0_f64, 1.0_f64);
    assert!(retried.await.unwrap());
    let cooldown = config.sections.auth_reconnect.cooldown;
    clock.advance(cooldown.saturating_sub(Duration::from_secs(1)));
    assert!(!watchdog.force_recreate("watchdog", None).await);
    assert_eq!(database.serving.observe().generation, 0);
    clock.advance(Duration::from_secs(1));
    assert!(watchdog.force_recreate("watchdog", None).await);
    assert_eq!(database.serving.observe().generation, 1);
    opened.lifecycle.stop().await;
    opened.running.shutdown().await;
    database.close().await;
}

async fn backend_pid(client: &Client) -> i32 {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0)
}

#![cfg(test)]

use crate::startup_checks::database_steps::lifecycle::postgres::PostgresLifecycle;
use betterlite_db::auth_reconnect::clock::{ReconnectClock, SystemClock};
use betterlite_db::auth_reconnect::lock::ReconnectLock as _;
use betterlite_db::auth_reconnect::policy::AuthReconnect;
use betterlite_db::auth_reconnect::probe::writer_is_read_only;
use betterlite_db::auth_reconnect::request::ReconnectHistory;
use betterlite_db::auth_reconnect::settings::ReconnectSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use deadpool_postgres::Client;
use secrecy::SecretString;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::time::Instant;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use betterlite_db::db_lifecycle::ProxyStateSink as _;
use betterlite_db::db_lifecycle::read_only::ReconnectControl as _;

use super::super::start_watchdog;
use super::{DirectGate, PostgresReconnect};
use crate::proxy_state::{ProxyState, ProxyStateVariable};
use crate::startup_checks::database_steps::tests::{ConfigDatabase, load_config};

#[tokio::test]
async fn reconnect_and_force_recreate_succeed_with_a_writable_database() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = recovery(&database, ReconnectHistory::default());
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
    let fresh_policy = recovery(&database, ReconnectHistory::default());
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
        serving_pool: Arc::clone(&database.serving),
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

fn recovery(
    database: &ConfigDatabase,
    history: ReconnectHistory<PostgresStore>,
) -> PostgresReconnect {
    let clock: Arc<dyn ReconnectClock> = Arc::new(SystemClock);
    PostgresReconnect {
        url: Some(SecretString::from("postgres://localhost/writer")),
        policy: AuthReconnect::new(
            engine(database),
            reconnect_settings(),
            clock,
            DirectGate,
            history,
        ),
    }
}

#[tokio::test]
async fn force_recreate_retires_a_session_held_across_it() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = recovery(&database, ReconnectHistory::default());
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
    assert_eq!(database.serving.generation.load(Ordering::SeqCst), 1);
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

#[tokio::test]
async fn force_recreate_declines_after_a_concurrent_recreate() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = Arc::new(recovery(&database, ReconnectHistory::default()));
    let hold = database
        .serving
        .recreate_gate
        .acquire(None)
        .await
        .unwrap()
        .expect("the recreate gate is free");
    let mut waiting = JoinSet::new();
    waiting.spawn({
        let policy = Arc::clone(&reconnect);
        async move { policy.force_recreate("concurrent", None).await }
    });
    assert!(
        timeout(Duration::from_millis(100), waiting.join_next())
            .await
            .is_err()
    );
    assert!(database.serving.recreate_locked(None).await.unwrap());
    assert_eq!(database.serving.generation.load(Ordering::SeqCst), 1);
    drop(hold);
    let outcome = waiting
        .join_next()
        .await
        .expect("the waiting task stays in the set")
        .expect("the waiting task does not panic");
    assert!(!outcome);
    assert_eq!(database.serving.generation.load(Ordering::SeqCst), 1);
    database.close().await;
}

#[derive(Clone)]
struct TestClock {
    now: Arc<Mutex<Instant>>,
}

impl TestClock {
    fn start() -> Self {
        Self {
            now: Arc::new(Mutex::new(Instant::now())),
        }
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
    let clock = Arc::new(TestClock::start());
    let clock_trait: Arc<dyn ReconnectClock> = Arc::clone(&clock);
    let url = Some(SecretString::from("postgres://localhost/writer"));
    let watchdog = start_watchdog(&config, &lifecycle, clock_trait, url);
    assert!(watchdog.read_only.recreate("first", None).await);
    assert_eq!(database.serving.generation.load(Ordering::SeqCst), 1);
    assert_eq!(watchdog.read_only.state.lock().unwrap().streak, 1);
    clock.advance(Duration::from_secs(4));
    assert!(!watchdog.read_only.recreate("inside cooldown", None).await);
    assert_eq!(database.serving.generation.load(Ordering::SeqCst), 1);
    clock.advance(Duration::from_secs(6).saturating_add(Duration::from_millis(1)));
    assert!(watchdog.read_only.recreate("after cooldown", None).await);
    assert_eq!(database.serving.generation.load(Ordering::SeqCst), 2);
    assert_eq!(watchdog.read_only.state.lock().unwrap().streak, 2);
    drop(watchdog);
    drop(lifecycle);
    database.close().await;
}

#[tokio::test]
async fn repeated_watchdog_failures_respect_cooldown_and_escalate() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = recovery(&database, ReconnectHistory::default());
    let after_cooldown = recovery(
        &database,
        ReconnectHistory {
            last_attempt: Some(Instant::now().checked_sub(Duration::from_secs(61)).unwrap()),
            consecutive_failures: 1,
            engine_dead: false,
            failed_repairs: Vec::new(),
        },
    );
    database.close().await;
    assert!(!reconnect.reconnect("first", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
    assert!(!reconnect.reconnect("second", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
    assert!(!reconnect.policy.snapshot().engine_dead);
    assert!(!reconnect.force_recreate("forced", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
    assert!(!reconnect.policy.snapshot().engine_dead);
    assert!(!after_cooldown.force_recreate("read-only", None).await);
    assert_eq!(after_cooldown.policy.snapshot().consecutive_failures, 2);
    assert!(after_cooldown.policy.snapshot().engine_dead);
}

async fn backend_pid(client: &Client) -> i32 {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0)
}

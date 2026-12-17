#![cfg(test)]

use std::io::Error as IoError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::Client;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{ReaderRecreate, ReaderRecreateFailure, ServingEngine, ServingReconnect};
use crate::auth_reconnect::clock::{ReconnectClock, SystemClock};
use crate::auth_reconnect::engine::ReconnectEngine as _;
use crate::auth_reconnect::request::ReconnectRequest;
use crate::auth_reconnect::settings::ReconnectSettings;
use crate::auth_reconnect::stale::StaleReadEngine;
use crate::combined_key_read::ports::PlanReconnect;
use crate::database_faults::reconnect::DbReconnect as _;
use crate::database_refresh::handle::{
    PoolFuture, PoolHandle as _, PoolProvider as _, PoolTransport,
};
use crate::database_refresh::native::{NativePool, NativePoolProvider};
use crate::database_refresh::native_recreate::NativePoolRecreate as _;
use crate::database_replica::availability::Availability;
use crate::db_lifecycle::read_only::ReconnectControl as _;

// combined_key_read keeps its cached-plan reason private, so the test sends the same text
const RECONNECT_REASON: &str = "postgres_cached_plan_error";
const UNREACHABLE: &str =
    "postgresql://betterlite:betterlite@127.0.0.1:1/betterlite?sslmode=disable";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn fixture() -> PostgresFixture {
    let configured = Environment::parse_from(["serving-reconnect-tests"])
        .url
        .map(SecretString::from);
    PostgresFixture::provision_with_statements(configured.as_ref(), Vec::new())
        .resolve()
        .await
        .expect("a Postgres fixture")
}

fn native_url(fixture: &PostgresFixture) -> SecretString {
    let raw = fixture.options.url.expose_secret();
    let separator = if raw.contains('?') { '&' } else { '?' };
    SecretString::from(format!("{raw}{separator}sslmode=disable"))
}

fn native_pool(url: &SecretString, max_size: usize) -> Arc<NativePool> {
    let transport = PoolTransport {
        max_size: Some(max_size),
    };
    Arc::new(
        NativePoolProvider
            .build(url, Some(&transport))
            .expect("the native pool builds"),
    )
}

struct TestClock {
    now: Mutex<Instant>,
}

impl TestClock {
    fn advance(&self, elapsed: Duration) {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        *now = now
            .checked_add(elapsed)
            .expect("the test clock never overflows");
    }
}

impl ReconnectClock for TestClock {
    fn now(&self) -> Instant {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct RecordingReader {
    calls: AtomicUsize,
    refuse: bool,
}

impl ReaderRecreate for RecordingReader {
    fn recreate(&self) -> PoolFuture<'_, (), ReaderRecreateFailure> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.refuse {
                return Err(ReaderRecreateFailure {
                    source: Arc::new(IoError::other("the reader refused the connection")),
                });
            }
            Ok(())
        })
    }
}

fn engine(pool: &Arc<NativePool>, reader: Option<Arc<dyn ReaderRecreate>>) -> ServingEngine {
    ServingEngine {
        pool: Arc::clone(pool),
        availability: Arc::new(Availability::default()),
        reader,
    }
}

fn serving(
    engine: ServingEngine,
    clock: Arc<dyn ReconnectClock>,
    url: Option<&SecretString>,
) -> Arc<ServingReconnect> {
    Arc::new(ServingReconnect::new(
        engine,
        ReconnectSettings::default(),
        clock,
        url.cloned(),
    ))
}

fn flags(reconnect: &ServingReconnect) -> &Availability {
    reconnect.policy.engine().availability.as_ref()
}

async fn backend_pid(client: &Client) -> i32 {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .expect("the backend pid query runs")
        .get(0)
}

async fn retry_attempt(reconnect: &Arc<ServingReconnect>) -> bool {
    let mut client = Arc::clone(reconnect);
    client
        .attempt_db_reconnect("serving-test", 10.0_f64, 1.0_f64)
        .await
        .expect("the timeouts are durations")
}

#[tokio::test]
async fn serving_reconnect_recreates_a_read_only_writer() {
    let fixture = fixture().await;
    let url = native_url(&fixture);
    let pool = native_pool(&url, 1);
    let session = pool.session().await.unwrap();
    session
        .batch_execute("SET SESSION default_transaction_read_only = on")
        .await
        .unwrap();
    drop(session);
    let reconnect = serving(engine(&pool, None), Arc::new(SystemClock), Some(&url));
    flags(&reconnect)
        .writer_unavailable
        .store(true, Ordering::SeqCst);
    assert!(retry_attempt(&reconnect).await);
    assert_eq!(pool.observe().generation, 1);
    let fresh = pool.session().await.unwrap();
    let read_only: String = fresh
        .query_one("SHOW transaction_read_only", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(read_only, "off");
    drop(fresh);
    assert!(!flags(&reconnect).writer_unavailable.load(Ordering::SeqCst));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn serving_reconnect_skips_a_writable_writer() {
    let fixture = fixture().await;
    let url = native_url(&fixture);
    let pool = native_pool(&url, 1);
    let session = pool.session().await.unwrap();
    let idle_pid = backend_pid(&session).await;
    drop(session);
    let reconnect = serving(engine(&pool, None), Arc::new(SystemClock), Some(&url));
    flags(&reconnect)
        .writer_unavailable
        .store(true, Ordering::SeqCst);
    assert!(retry_attempt(&reconnect).await);
    assert_eq!(pool.observe().generation, 0);
    let reused = pool.session().await.unwrap();
    assert_eq!(backend_pid(&reused).await, idle_pid);
    drop(reused);
    assert!(!flags(&reconnect).writer_unavailable.load(Ordering::SeqCst));
    pool.close();
    fixture.close_async().await.unwrap();
}

// combined_key_read's cached-plan request carries no URL and forces the recreate
const fn cached_plan_request<'request>() -> ReconnectRequest<'request> {
    ReconnectRequest {
        reason: RECONNECT_REASON,
        force: false,
        force_recreate: true,
        timeout: None,
        lock_timeout: None,
        database_url: None,
    }
}

#[tokio::test]
async fn serving_plan_reconnect_fills_the_database_url() {
    let fixture = fixture().await;
    let url = native_url(&fixture);
    let pool = native_pool(&url, 2);
    let reconnect = serving(engine(&pool, None), Arc::new(SystemClock), Some(&url));
    let stale = StaleReadEngine::observe(&reconnect.read_target());
    let request = cached_plan_request();
    let first = PlanReconnect::attempt(reconnect.as_ref(), &request, stale.as_ref()).await;
    assert!(first.expect("the attempt answers"));
    assert_eq!(pool.observe().generation, 1);
    let without_url = serving(engine(&pool, None), Arc::new(SystemClock), None);
    let stale_again = StaleReadEngine::observe(&without_url.read_target());
    let second = PlanReconnect::attempt(without_url.as_ref(), &request, stale_again.as_ref()).await;
    assert!(!second.expect("the attempt answers"));
    assert_eq!(without_url.policy.snapshot().consecutive_failures, 1);
    assert_eq!(pool.observe().generation, 1);
    pool.close();
    fixture.close_async().await.unwrap();
}

// the test recreates the pool while force_recreate waits on the gate, so its own recreate finds a newer generation
async fn force_recreate_behind_a_held_gate(
    pool: &Arc<NativePool>,
    reconnect: &Arc<ServingReconnect>,
) -> bool {
    let hold = pool
        .acquire_recreate_gate(None)
        .await
        .expect("the recreate gate is free");
    let waiting_reconnect = Arc::clone(reconnect);
    let mut waiting = JoinSet::new();
    waiting.spawn(async move { waiting_reconnect.force_recreate("held gate", None).await });
    let Err(_elapsed) = timeout(Duration::from_millis(200), waiting.join_next()).await else {
        panic!("force_recreate must wait on the held recreate gate");
    };
    assert!(pool.recreate_locked(None).await.unwrap());
    drop(hold);
    waiting
        .join_next()
        .await
        .expect("the waiting task stays in the set")
        .expect("the waiting task does not panic")
}

#[tokio::test]
async fn serving_forced_reconnect_declines_a_moved_generation() {
    let fixture = fixture().await;
    let url = native_url(&fixture);
    let pool = native_pool(&url, 2);
    let reconnect = serving(engine(&pool, None), Arc::new(SystemClock), Some(&url));
    assert!(!force_recreate_behind_a_held_gate(&pool, &reconnect).await);
    assert_eq!(pool.observe().generation, 1);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 0);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn serving_reconnect_counts_a_failed_recreate() {
    let url = SecretString::from(UNREACHABLE);
    let pool = native_pool(&url, 1);
    let reconnect = serving(engine(&pool, None), Arc::new(SystemClock), Some(&url));
    let limit = Some(Duration::from_secs(10));
    assert!(!reconnect.force_recreate("unreachable", limit).await);
    assert_eq!(pool.observe().generation, 0);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
}

#[tokio::test]
async fn serving_reconnect_reports_the_auth_timeouts() {
    let url = SecretString::from(UNREACHABLE);
    let pool = native_pool(&url, 1);
    let reconnect = serving(engine(&pool, None), Arc::new(SystemClock), Some(&url));
    assert_eq!(reconnect.reconnect_timeout_seconds(), Some(2.0_f64));
    assert_eq!(reconnect.reconnect_lock_timeout_seconds(), Some(0.1_f64));
}

#[tokio::test]
async fn serving_reconnect_refuses_a_negative_timeout() {
    let url = SecretString::from(UNREACHABLE);
    let pool = native_pool(&url, 1);
    let mut reconnect = serving(engine(&pool, None), Arc::new(SystemClock), Some(&url));
    let timeout_error = reconnect
        .attempt_db_reconnect("negative", -1.0_f64, 0.1_f64)
        .await
        .unwrap_err();
    assert!(timeout_error.message.contains("-1"));
    let lock_error = reconnect
        .attempt_db_reconnect("negative", 2.0_f64, -2.0_f64)
        .await
        .unwrap_err();
    assert!(lock_error.message.contains("-2"));
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 0);
}

#[tokio::test]
async fn serving_callers_share_one_cooldown() {
    let fixture = fixture().await;
    let url = native_url(&fixture);
    let pool = native_pool(&url, 2);
    let clock = Arc::new(TestClock {
        now: Mutex::new(Instant::now()),
    });
    let shared_clock: Arc<dyn ReconnectClock> = Arc::<TestClock>::clone(&clock);
    let reconnect = serving(engine(&pool, None), shared_clock, Some(&url));
    assert!(retry_attempt(&reconnect).await);
    let unavailable = &flags(&reconnect).writer_unavailable;
    unavailable.store(true, Ordering::SeqCst);
    clock.advance(Duration::from_secs(14));
    assert!(!reconnect.reconnect("inside cooldown", None).await);
    assert!(unavailable.load(Ordering::SeqCst));
    clock.advance(Duration::from_secs(1));
    assert!(reconnect.reconnect("after cooldown", None).await);
    assert!(!unavailable.load(Ordering::SeqCst));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn serving_recreate_runs_the_reader_after_the_writer() {
    let fixture = fixture().await;
    let url = native_url(&fixture);
    let pool = native_pool(&url, 2);
    let reader = Arc::new(RecordingReader::default());
    let recording: Arc<dyn ReaderRecreate> = Arc::<RecordingReader>::clone(&reader);
    let direct = engine(&pool, Some(recording));
    direct
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    assert!(direct.recreate(&url, Some(0)).await.unwrap());
    assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
    assert!(
        !direct
            .availability
            .reader_unavailable
            .load(Ordering::SeqCst)
    );
    assert!(!direct.recreate(&url, Some(0)).await.unwrap());
    assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
    let refusing: Arc<dyn ReaderRecreate> = Arc::new(RecordingReader {
        calls: AtomicUsize::new(0),
        refuse: true,
    });
    let reconnect = serving(
        engine(&pool, Some(refusing)),
        Arc::new(SystemClock),
        Some(&url),
    );
    assert!(reconnect.force_recreate("refusing reader", None).await);
    assert_eq!(pool.observe().generation, 2);
    assert!(flags(&reconnect).reader_unavailable.load(Ordering::SeqCst));
    pool.close();
    fixture.close_async().await.unwrap();
}

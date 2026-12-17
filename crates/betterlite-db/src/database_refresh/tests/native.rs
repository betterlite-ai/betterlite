use std::net::Ipv4Addr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use betterlite_postgres_fixture::connection::PostgresFixture;
use deadpool_postgres::{Client, Hook, Metrics, PoolError};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;

use crate::database_refresh::handle::{PoolHandle as _, PoolProvider as _, PoolTransport};
use crate::database_refresh::native::{NativePool, NativePoolError, NativePoolProvider};
use crate::database_refresh::native_connect::NativeUrlSwitch as _;
use crate::database_refresh::native_recreate::{NativePoolRecreate as _, retirement_hook};
use crate::postgres_store::session::PostgresStore;

use super::support::{postgres_fixture, secret};

#[test]
fn native_pool_build_honors_transport() {
    let provider = NativePoolProvider;
    let url = secret("postgresql://user:password@127.0.0.1:5432/database");
    let transport = PoolTransport { max_size: Some(3) };
    let tuned = provider
        .build(&url, Some(&transport))
        .expect("the tuned pool builds");
    assert_eq!(tuned.pool.status().max_size, 3);
    let defaulted = provider.build(&url, None).expect("the default pool builds");
    assert_ne!(defaulted.pool.status().max_size, 3);
}

#[test]
fn native_pool_build_rejects_invalid_url() {
    let provider = NativePoolProvider;
    let error = provider
        .build(&secret("not a database url"), None)
        .err()
        .expect("an invalid URL fails");
    assert!(matches!(error, NativePoolError::Options { .. }));
}

fn native_url(fixture: &PostgresFixture) -> SecretString {
    let raw = fixture.options.url.expose_secret();
    let separator = if raw.contains('?') { '&' } else { '?' };
    secret(&format!("{raw}{separator}sslmode=disable"))
}

fn native_pool(url: &SecretString, max_size: usize) -> NativePool {
    NativePoolProvider
        .build(
            url,
            Some(&PoolTransport {
                max_size: Some(max_size),
            }),
        )
        .expect("the native pool builds")
}

async fn client_pid(client: &Client) -> i32 {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .expect("the backend pid query runs")
        .get(0)
}

async fn store_pid(store: &PostgresStore) -> i32 {
    let session = store.session().await.expect("a store session");
    let pid = client_pid(&session).await;
    drop(session);
    pid
}

#[tokio::test]
async fn native_recreate_moves_every_store_clone_to_fresh_sessions() {
    let fixture = postgres_fixture().await;
    let pool = native_pool(&native_url(&fixture), 2);
    let first_store = pool.store();
    let second_store = pool.store();
    let first_before = first_store.session().await.unwrap();
    let second_before = second_store.session().await.unwrap();
    let first_before_pid = client_pid(&first_before).await;
    let second_before_pid = client_pid(&second_before).await;
    assert_ne!(first_before_pid, second_before_pid);
    drop(first_before);
    drop(second_before);
    assert!(pool.recreate_locked(None).await.unwrap());
    assert_eq!(pool.generation.load(Ordering::SeqCst), 1);
    let first_after = first_store.session().await.unwrap();
    let second_after = second_store.session().await.unwrap();
    let first_after_pid = client_pid(&first_after).await;
    let second_after_pid = client_pid(&second_after).await;
    assert_ne!(first_after_pid, first_before_pid);
    assert_ne!(second_after_pid, second_before_pid);
    assert_ne!(first_after_pid, second_after_pid);
    drop(first_after);
    drop(second_after);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn native_recreate_discards_a_session_returned_after_it() {
    let fixture = postgres_fixture().await;
    let pool = native_pool(&native_url(&fixture), 2);
    let held = pool.session().await.unwrap();
    let held_pid = client_pid(&held).await;
    assert!(pool.recreate_locked(None).await.unwrap());
    assert_eq!(pool.generation.load(Ordering::SeqCst), 1);
    drop(held);
    let first = pool.session().await.unwrap();
    let second = pool.session().await.unwrap();
    assert_ne!(client_pid(&first).await, held_pid);
    assert_ne!(client_pid(&second).await, held_pid);
    drop(first);
    drop(second);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn native_recreate_declines_a_moved_generation() {
    let fixture = postgres_fixture().await;
    let pool = native_pool(&native_url(&fixture), 1);
    assert!(pool.recreate_locked(None).await.unwrap());
    assert_eq!(pool.generation.load(Ordering::SeqCst), 1);
    let first_store = pool.store();
    let idle_pid = store_pid(&first_store).await;
    assert!(!pool.recreate_locked(Some(0)).await.unwrap());
    assert_eq!(pool.generation.load(Ordering::SeqCst), 1);
    assert_eq!(store_pid(&first_store).await, idle_pid);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn native_recreate_reports_a_failed_connect() {
    let url = secret("postgresql://betterlite:betterlite@127.0.0.1:1/betterlite?sslmode=disable");
    let pool = native_pool(&url, 1);
    let error = pool
        .recreate_locked(None)
        .await
        .expect_err("the recreate fails");
    assert!(matches!(error, NativePoolError::Open { .. }));
    assert_eq!(pool.generation.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn native_recreate_connects_an_initially_disconnected_pool() {
    let fixture = postgres_fixture().await;
    let pool = native_pool(&native_url(&fixture), 1);
    assert!(!pool.is_connected());
    assert!(!pool.observe().connected);
    assert!(pool.recreate_locked(None).await.unwrap());
    assert!(pool.is_connected());
    assert!(pool.observe().connected);
    assert_eq!(pool.generation.load(Ordering::SeqCst), 1);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn native_recreate_clears_connected_when_replacement_fails() {
    let fixture = postgres_fixture().await;
    let pool = native_pool(&native_url(&fixture), 1);
    assert!(pool.recreate_locked(None).await.unwrap());
    assert!(pool.is_connected());
    assert_eq!(pool.generation.load(Ordering::SeqCst), 1);
    fixture.close_async().await.unwrap();
    let error = pool
        .recreate_locked(None)
        .await
        .expect_err("the replacement connect fails once the database is gone");
    assert!(matches!(error, NativePoolError::Open { .. }));
    assert!(!pool.is_connected());
    assert!(!pool.observe().connected);
    assert_eq!(pool.generation.load(Ordering::SeqCst), 1);
    pool.close();
}

#[tokio::test]
async fn native_recreate_hook_retires_sessions_before_the_mark() {
    let fixture = postgres_fixture().await;
    let pool = native_pool(&native_url(&fixture), 1);
    let mut session = pool.session().await.unwrap();
    let (retired_at, hook) = retirement_hook();
    let Hook::Fn(check) = hook else {
        panic!("the retirement hook is synchronous");
    };
    let created = Instant::now();
    let metrics = Metrics {
        created,
        recycled: None,
        recycle_count: 0,
    };
    check(&mut session, &metrics).expect("an unretired session passes");
    *retired_at.lock().unwrap() = Some(created);
    check(&mut session, &metrics).expect("a session created at the mark is kept");
    let earlier = Metrics {
        created: created
            .checked_sub(Duration::from_millis(1))
            .expect("the test mark has an earlier instant"),
        recycled: None,
        recycle_count: 0,
    };
    check(&mut session, &earlier).expect_err("a session created before the mark is retired");
    let later = Metrics {
        created: created
            .checked_add(Duration::from_millis(1))
            .expect("the test mark has a later instant"),
        recycled: None,
        recycle_count: 0,
    };
    check(&mut session, &later).expect("a session created after the mark is kept");
    drop(session);
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn current_database(client: &Client) -> String {
    client
        .query_one("SELECT current_database()::text", &[])
        .await
        .expect("the database name query runs")
        .get(0)
}

fn fixture_database(fixture: &PostgresFixture) -> String {
    fixture
        .options
        .config
        .get_dbname()
        .expect("the fixture names its database")
        .to_owned()
}

fn missing_database(url: &SecretString) -> SecretString {
    let mut parsed = url::Url::parse(url.expose_secret()).expect("the fixture URL parses");
    parsed.set_path("/betterlite_missing_database");
    secret(parsed.as_str())
}

#[tokio::test]
async fn native_switch_url_moves_new_sessions_to_the_new_url() {
    let first = postgres_fixture().await;
    let second = postgres_fixture().await;
    let first_name = fixture_database(&first);
    let second_name = fixture_database(&second);
    assert_ne!(first_name, second_name);
    let pool = native_pool(&native_url(&first), 2);
    let before = pool.session().await.unwrap();
    assert_eq!(current_database(&before).await, first_name);
    pool.switch_url(&native_url(&second))
        .await
        .expect("the second database accepts the switch");
    let after = pool.session().await.unwrap();
    assert_eq!(current_database(&after).await, second_name);
    assert_eq!(current_database(&before).await, first_name);
    drop(before);
    drop(after);
    pool.close();
    first.close_async().await.unwrap();
    second.close_async().await.unwrap();
}

#[tokio::test]
async fn native_switch_url_keeps_the_old_url_when_refused() {
    let fixture = postgres_fixture().await;
    let name = fixture_database(&fixture);
    let url = native_url(&fixture);
    let pool = native_pool(&url, 1);
    let refused = pool
        .switch_url(&missing_database(&url))
        .await
        .expect_err("the server refuses a missing database");
    assert!(
        matches!(
            refused,
            NativePoolError::Open {
                source: PoolError::Backend(_)
            }
        ),
        "{refused:?}"
    );
    let malformed = pool
        .switch_url(&secret("not a database url"))
        .await
        .expect_err("a malformed URL fails before any connect");
    assert!(
        matches!(malformed, NativePoolError::Options { .. }),
        "{malformed:?}"
    );
    let session = pool.session().await.unwrap();
    assert_eq!(current_database(&session).await, name);
    drop(session);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn native_switch_url_times_out_on_a_silent_host() {
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("a local listener binds");
    let port = silent
        .local_addr()
        .expect("the listener has an address")
        .port();
    let pool = native_pool(
        &secret("postgresql://user:password@127.0.0.1:5432/database?sslmode=disable"),
        1,
    );
    let silent_url =
        format!("postgresql://user:password@127.0.0.1:{port}/database?sslmode=disable");
    let error = pool
        .switch_url(&secret(&silent_url))
        .await
        .expect_err("a host that never answers the startup message times out");
    assert!(matches!(error, NativePoolError::Timeout), "{error:?}");
    let current = pool.connector.current.lock().unwrap();
    assert_eq!(current.config.get_ports(), [5432_u16]);
    drop(current);
    pool.close();
}

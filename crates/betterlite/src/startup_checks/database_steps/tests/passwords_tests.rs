use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_management::password_policy::migration::PasswordStore as _;
use deadpool_postgres::{Manager, Pool};
use secrecy::ExposeSecret as _;
use tokio_postgres::error::SqlState;
use tokio_postgres::{Config as PgConfig, NoTls};

use super::super::migrate_passwords;
use super::super::passwords::{PasswordStoreError, PostgresPasswords};
use super::support::capture_logs;
use super::{SELECT_USER_PASSWORD, close_opened, execute_sql, open_fixture, query_value};

const INSERT_OLD_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "password", "updated_at") VALUES ($1, $2, TIMESTAMP '2000-01-01 00:00:00')"#;
const UPDATE_USER_PASSWORD: &str =
    r#"UPDATE "LiteLLM_UserTable" SET "password" = $1 WHERE "user_id" = $2"#;
const SELECT_ADVANCED: &str = r#"SELECT count(*)::bigint FROM "LiteLLM_UserTable" WHERE "user_id" = $1 AND "updated_at" > TIMESTAMP '2020-01-01 00:00:00'"#;
const LOCK_TABLE: &str = r#"LOCK TABLE "LiteLLM_UserTable" IN ACCESS EXCLUSIVE MODE"#;

fn password_store(store: &Arc<PostgresStore>, timeout: Duration) -> PostgresPasswords {
    PostgresPasswords {
        store: Arc::clone(store),
        timeout,
        originals: Mutex::new(BTreeMap::new()),
        attempted: AtomicUsize::new(0),
        rewritten: AtomicUsize::new(0),
    }
}

fn store_with_pool(fixture: &PostgresFixture, max_size: usize) -> (Pool, Arc<PostgresStore>) {
    let pg_config: PgConfig = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(pg_config, NoTls))
        .max_size(max_size)
        .build()
        .unwrap();
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    (pool, store)
}

fn assert_timeout(error: PasswordStoreError, expected: &str, limit: Duration) {
    let text = error.to_string();
    assert!(text.contains("timed out"));
    match error {
        PasswordStoreError::Timeout { operation, after } => {
            assert_eq!(operation, expected);
            assert_eq!(after, limit);
        }
        PasswordStoreError::Database { source } => {
            panic!("expected a timeout, got a database error: {source}");
        }
    }
}

async fn seed_old_user(store: &PostgresStore, user: &str, password: Option<&str>) {
    execute_sql(store, INSERT_OLD_USER, &[&user, &password]).await;
}

async fn password_of(store: &PostgresStore, user: &str) -> String {
    query_value(store, SELECT_USER_PASSWORD, user).await
}

async fn advanced(store: &PostgresStore, user: &str) -> i64 {
    query_value(store, SELECT_ADVANCED, user).await
}

#[tokio::test]
async fn migrate_passwords_advances_updated_at_only_for_migrated_rows() {
    let (fixture, opened) = open_fixture(None).await;
    let store = &opened.handle.store;
    let sha256 = "a".repeat(64);
    seed_old_user(store, "alice", Some("hunter2")).await;
    seed_old_user(store, "bob", Some("scrypt:abc")).await;
    seed_old_user(store, "carol", Some(sha256.as_str())).await;
    seed_old_user(store, "dave", Some("")).await;

    let report = migrate_passwords(&opened.handle).await.unwrap();
    assert_eq!(report, "Migrated 1 plaintext passwords to scrypt");
    let migrated = password_of(store, "alice").await;
    assert!(migrated.starts_with("scrypt:"));
    assert_ne!(migrated, "hunter2");
    assert_eq!(advanced(store, "alice").await, 1);

    assert_eq!(password_of(store, "bob").await, "scrypt:abc");
    assert_eq!(advanced(store, "bob").await, 0);
    assert_eq!(password_of(store, "carol").await, sha256);
    assert_eq!(advanced(store, "carol").await, 0);
    assert_eq!(password_of(store, "dave").await, "");
    assert_eq!(advanced(store, "dave").await, 0);
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn set_password_preserves_a_concurrent_reset() {
    let (fixture, opened) = open_fixture(None).await;
    let store = &opened.handle.store;
    seed_old_user(store, "alice", Some("hunter2")).await;
    seed_old_user(store, "bob", Some("hunter3")).await;
    let passwords = password_store(store, Duration::from_secs(5));
    let users = passwords.users_with_passwords().await.unwrap();
    assert_eq!(users.len(), 2);

    execute_sql(store, UPDATE_USER_PASSWORD, &[&"reset-by-user", &"alice"]).await;
    let (logs, _guard) = capture_logs();
    passwords
        .set_password("alice", "scrypt:stale")
        .await
        .unwrap();
    assert_eq!(password_of(store, "alice").await, "reset-by-user");
    assert!(
        logs.contents()
            .contains("skipped a user whose password changed after it was read: alice")
    );
    assert_eq!(passwords.rewritten.load(Ordering::SeqCst), 0);
    assert_eq!(passwords.attempted.load(Ordering::SeqCst), 1);

    passwords.set_password("bob", "scrypt:fresh").await.unwrap();
    assert_eq!(password_of(store, "bob").await, "scrypt:fresh");
    assert_eq!(passwords.rewritten.load(Ordering::SeqCst), 1);
    assert_eq!(passwords.attempted.load(Ordering::SeqCst), 2);
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn set_password_skips_a_missing_original() {
    let (fixture, opened) = open_fixture(None).await;
    let passwords = password_store(&opened.handle.store, Duration::from_secs(5));
    let (logs, _guard) = capture_logs();
    passwords
        .set_password("ghost", "scrypt:never")
        .await
        .unwrap();
    assert!(
        logs.contents()
            .contains("skipped a user without a stored password: ghost")
    );
    assert_eq!(passwords.attempted.load(Ordering::SeqCst), 1);
    assert_eq!(passwords.rewritten.load(Ordering::SeqCst), 0);
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn users_with_passwords_times_out_waiting_for_a_session() {
    let (fixture, opened) = open_fixture(None).await;
    let (pool, store) = store_with_pool(&fixture, 1);
    let held = store.session().await.unwrap();
    let limit = Duration::from_millis(250);
    let passwords = password_store(&store, limit);
    let error = passwords.users_with_passwords().await.unwrap_err();
    assert_timeout(error, "session", limit);
    drop(held);
    drop(passwords);
    pool.close();
    drop(store);
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn users_with_passwords_times_out_on_a_blocked_read() {
    let (fixture, opened) = open_fixture(None).await;
    seed_old_user(&opened.handle.store, "alice", Some("hunter2")).await;
    let (pool, store) = store_with_pool(&fixture, 2);
    let mut blocker = store.session().await.unwrap();
    let transaction = blocker.transaction().await.unwrap();
    transaction.batch_execute(LOCK_TABLE).await.unwrap();
    let limit = Duration::from_millis(250);
    let passwords = password_store(&store, limit);
    let error = passwords.users_with_passwords().await.unwrap_err();
    assert_timeout(error, "read", limit);
    transaction.rollback().await.unwrap();
    drop(blocker);
    drop(passwords);
    pool.close();
    drop(store);
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn set_password_times_out_on_a_blocked_update() {
    let (fixture, opened) = open_fixture(None).await;
    let store = &opened.handle.store;
    seed_old_user(store, "alice", Some("hunter2")).await;
    let (pool, custom_store) = store_with_pool(&fixture, 2);
    let limit = Duration::from_millis(250);
    let passwords = password_store(&custom_store, limit);
    let users = passwords.users_with_passwords().await.unwrap();
    assert_eq!(users.len(), 1);

    let mut blocker = custom_store.session().await.unwrap();
    let transaction = blocker.transaction().await.unwrap();
    transaction
        .execute(UPDATE_USER_PASSWORD, &[&"locked", &"alice"])
        .await
        .unwrap();
    let error = passwords
        .set_password("alice", "scrypt:new")
        .await
        .unwrap_err();
    assert_timeout(error, "update", limit);
    assert_eq!(passwords.attempted.load(Ordering::SeqCst), 1);
    assert_eq!(passwords.rewritten.load(Ordering::SeqCst), 0);
    transaction.rollback().await.unwrap();
    assert_eq!(pool.status().size, 1);
    blocker
        .batch_execute(r#"SELECT * FROM "LiteLLM_UserTable" FOR UPDATE"#)
        .await
        .unwrap();
    drop(blocker);
    assert_eq!(password_of(store, "alice").await, "hunter2");
    drop(passwords);
    pool.close();
    drop(custom_store);
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn users_with_passwords_maps_database_failures() {
    let (fixture, opened) = open_fixture(None).await;
    let session = opened.handle.store.session().await.unwrap();
    session
        .batch_execute(r#"ALTER TABLE "LiteLLM_UserTable" RENAME TO unavailable_users"#)
        .await
        .unwrap();
    drop(session);
    let passwords = password_store(&opened.handle.store, Duration::from_secs(5));
    let error = passwords.users_with_passwords().await.unwrap_err();
    let text = error.to_string();
    assert!(text.contains("database operation failed"));
    match error {
        PasswordStoreError::Database { source } => {
            assert!(
                matches!(source, DbError::SqlState { code, .. } if code == SqlState::UNDEFINED_TABLE)
            );
        }
        PasswordStoreError::Timeout { operation, after } => {
            panic!("expected a database error, got a timeout: {operation} {after:?}");
        }
    }
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn password_update_redacts_both_driver_parameters() {
    let (fixture, opened) = open_fixture(None).await;
    let store = &opened.handle.store;
    seed_old_user(store, "redaction-probe", Some("sensitive-original")).await;
    let passwords = password_store(store, Duration::from_secs(5));
    let users = passwords.users_with_passwords().await.unwrap();
    assert_eq!(users.len(), 1);
    let (logs, _guard) = capture_logs();
    passwords
        .set_password("redaction-probe", "scrypt:sensitive-replacement")
        .await
        .unwrap();
    let text = logs.contents();
    assert!(text.contains("with parameters:"));
    assert!(text.contains("redaction-probe"));
    assert!(text.contains("[REDACTED], [REDACTED]"));
    assert!(!text.contains("sensitive-original"));
    assert!(!text.contains("sensitive-replacement"));
    assert!(passwords.originals.lock().unwrap().is_empty());
    assert_eq!(
        password_of(store, "redaction-probe").await,
        "scrypt:sensitive-replacement"
    );
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn password_update_classifies_server_cancellation_as_timeout() {
    let (fixture, opened) = open_fixture(None).await;
    let store = &opened.handle.store;
    seed_old_user(store, "cancelled", Some("initial")).await;
    let session = store.session().await.unwrap();
    session
        .batch_execute(
            r#"
        CREATE FUNCTION cancel_password_update() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            RAISE EXCEPTION 'statement timeout' USING ERRCODE = '57014';
        END;
        $$;
        CREATE TRIGGER cancel_update BEFORE UPDATE ON "LiteLLM_UserTable"
        FOR EACH ROW EXECUTE FUNCTION cancel_password_update();"#,
        )
        .await
        .unwrap();
    drop(session);
    let limit = Duration::from_secs(5);
    let passwords = password_store(store, limit);
    let users = passwords.users_with_passwords().await.unwrap();
    assert_eq!(users.len(), 1);
    let error = passwords
        .set_password("cancelled", "scrypt:changed")
        .await
        .unwrap_err();
    assert_timeout(error, "update", limit);
    assert_eq!(password_of(store, "cancelled").await, "initial");
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn deferred_password_trigger_cannot_commit_after_the_update_deadline() {
    let (fixture, opened) = open_fixture(None).await;
    let store = &opened.handle.store;
    seed_old_user(store, "slow", Some("initial")).await;
    let client = store.session().await.unwrap();
    client
        .batch_execute(
            r#"
        CREATE FUNCTION slow_write() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(0.35); RETURN NEW; END $$;
        CREATE TRIGGER slow_update BEFORE UPDATE ON "LiteLLM_UserTable"
        FOR EACH ROW EXECUTE FUNCTION slow_write();
        CREATE CONSTRAINT TRIGGER slow_commit AFTER UPDATE ON "LiteLLM_UserTable"
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow_write();
    "#,
        )
        .await
        .unwrap();
    let (pool, isolated) = store_with_pool(&fixture, 1);
    let limit = Duration::from_millis(500);
    let passwords = password_store(&isolated, limit);
    let users = passwords.users_with_passwords().await.unwrap();
    assert_eq!(users.len(), 1);
    let error = passwords
        .set_password("slow", "scrypt:late")
        .await
        .unwrap_err();
    assert_timeout(error, "update", limit);
    assert_eq!(pool.status().size, 0);
    client
        .batch_execute(r#"SELECT * FROM "LiteLLM_UserTable" FOR UPDATE"#)
        .await
        .unwrap();
    assert_eq!(password_of(store, "slow").await, "initial");
    drop(client);
    pool.close();
    close_opened(opened, fixture).await;
}

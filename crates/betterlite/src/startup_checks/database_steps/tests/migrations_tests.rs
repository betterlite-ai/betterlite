use std::io;
use std::sync::Arc;

use super::reported;
use betterlite_config::types::Config;
use betterlite_db::database_reencryption::MigrationError;
use betterlite_db::database_reencryption::outcome::{MigrationFailure, MigrationOutcome};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use secrecy::SecretString;

use super::super::migrations::{Operation, RotationOutcome, StoredValuesFailure};
use super::super::{DatabaseStepError, run_migrations};
use super::{ConfigDatabase, load_config};
use crate::deployment_sync::ports::DatabaseHandle;
use futures_util::FutureExt as _;
use std::error::Error as _;
use std::time::Duration;
use tokio::time::error::Elapsed;

fn migration_config(tolerated: bool) -> Config {
    let source = if tolerated {
        "general_settings:\n  master_key: current\n  allow_requests_on_db_unavailable: true\n"
    } else {
        "general_settings:\n  master_key: current\n"
    };
    load_config(source, &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "previous")])
}

fn no_pool_handle() -> DatabaseHandle {
    DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
    }
}

async fn failing_migration_database(code: &str, secret: &str) -> ConfigDatabase {
    let statements = vec![
        format!(
            "CREATE FUNCTION fail_secret_read() RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'secret {secret} could not be read' USING ERRCODE = '{code}'; END $$"
        ),
        String::from(
            r#"CREATE VIEW "LiteLLM_Config" AS SELECT 'probe'::text AS param_name, (CASE WHEN fail_secret_read() THEN NULL::jsonb END) AS param_value"#,
        ),
    ];
    ConfigDatabase::open(statements).await
}

#[tokio::test]
async fn run_migrations_tolerates_a_session_transport_failure() {
    let handle = no_pool_handle();
    let outcome = run_migrations(
        &handle,
        &migration_config(true),
        Some(&SecretString::from("current")),
    )
    .await
    .unwrap()
    .expect("a tolerated failure yields an outcome");
    let MigrationOutcome::Failed(failure) = reported(outcome) else {
        panic!("expected a failed migration outcome");
    };
    assert_eq!(failure.class, "ConnectError");
    assert_eq!(failure.message, "the database connection is unavailable");
    assert!(matches!(failure.cause, MigrationError::Connect(_)));
}

#[tokio::test]
async fn run_migrations_tolerates_a_connection_read_failure() {
    let secret = "driver-secret-08006";
    let database = failing_migration_database("08006", secret).await;
    let outcome = run_migrations(
        &database.handle,
        &migration_config(true),
        Some(&SecretString::from("current")),
    )
    .await
    .unwrap()
    .expect("a tolerated failure yields an outcome");
    let MigrationOutcome::Failed(failure) = reported(outcome) else {
        panic!("expected a failed migration outcome");
    };
    let debug = format!("{failure:?}");
    assert!(!debug.contains(secret));
    assert_eq!(failure.class, "PostgresReadError");
    assert_eq!(failure.message, "the database read failed");
    assert!(matches!(failure.cause, MigrationError::Read(_)));
    database.close().await;
}

#[tokio::test]
async fn run_migrations_propagates_connection_failure_without_tolerance() {
    let secret = "driver-secret-08006";
    let database = failing_migration_database("08006", secret).await;
    let error = run_migrations(
        &database.handle,
        &migration_config(false),
        Some(&SecretString::from("current")),
    )
    .await
    .unwrap_err();
    let debug = format!("{error:?}");
    let display = error.to_string();
    assert!(!debug.contains(secret));
    assert!(!display.contains(secret));
    assert!(display.contains("the stored values could not be migrated"));
    let DatabaseStepError::StoredValues { source } = error else {
        panic!("expected a stored values failure");
    };
    assert!(matches!(source.0.cause, MigrationError::Read(_)));
    database.close().await;
}

#[tokio::test]
async fn run_migrations_rejects_a_permanent_failure_when_tolerated() {
    let secret = "driver-secret-42p01";
    let database = failing_migration_database("42P01", secret).await;
    let error = run_migrations(
        &database.handle,
        &migration_config(true),
        Some(&SecretString::from("current")),
    )
    .await
    .unwrap_err();
    assert!(!format!("{error:?}").contains(secret));
    let DatabaseStepError::StoredValues { source } = error else {
        panic!("expected a stored values failure");
    };
    assert_eq!(source.0.class, "PostgresReadError");
    assert_eq!(source.0.message, "the database read failed");
    assert!(matches!(&source.0.cause, MigrationError::Read(_)));
    database.close().await;
}

#[test]
fn stored_values_failure_scrubs_driver_diagnostics() {
    let leaked = "super-secret-driver-detail";
    let cause = MigrationError::Logger(io::Error::other(format!("driver leaked {leaked}")));
    let secret = SecretString::from(leaked);
    let failure = MigrationFailure::from_cause(cause, &[&secret]);
    let wrapped = StoredValuesFailure(failure);
    let wrapped_debug = format!("{wrapped:?}");
    assert!(!wrapped_debug.contains(leaked));
    assert!(wrapped_debug.contains("[redacted]"));
    assert!(matches!(&wrapped.0.cause, MigrationError::Logger(_)));

    let error = DatabaseStepError::StoredValues {
        source: Box::new(wrapped),
    };
    let debug = format!("{error:?}");
    let display = error.to_string();
    assert!(!debug.contains(leaked));
    assert!(!display.contains(leaked));
    assert!(debug.contains("[redacted]"));
    assert!(display.contains("driver leaked [redacted]"));
    let DatabaseStepError::StoredValues { source } = error else {
        panic!("expected a stored values failure");
    };
    assert!(matches!(&source.0.cause, MigrationError::Logger(_)));
}

#[tokio::test]
async fn exhausted_rotation_pool_obeys_the_outage_policy() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let first = database.handle.store.session().await.unwrap();
    let second = database.handle.store.session().await.unwrap();
    let key = SecretString::from("current");
    let outcome = run_migrations(&database.handle, &migration_config(true), Some(&key))
        .await
        .unwrap();
    let Some(RotationOutcome::TimedOut(deadline)) = outcome else {
        panic!("expected a tolerated timeout");
    };
    assert!(matches!(deadline.operation, Operation::Connect));
    assert_eq!(deadline.limit, Duration::from_secs(5));
    assert!(
        deadline
            .source()
            .unwrap()
            .downcast_ref::<Elapsed>()
            .is_some()
    );
    let error = run_migrations(&database.handle, &migration_config(false), Some(&key))
        .await
        .unwrap_err();
    let DatabaseStepError::Deadline(fatal) = error else {
        panic!("expected a fatal timeout");
    };
    assert!(matches!(fatal.operation, Operation::Connect));
    assert!(fatal.source().unwrap().downcast_ref::<Elapsed>().is_some());
    drop((first, second));
    database.close().await;
}

#[tokio::test]
async fn independently_cancelled_rotation_is_fatal_even_with_outage_tolerance() {
    let database = ConfigDatabase::open(vec![
        String::from("CREATE FUNCTION interrupt_read() RETURNS jsonb LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_cancel_backend(pg_backend_pid()); PERFORM pg_sleep(1); RETURN NULL; END $$"),
        String::from(r#"CREATE VIEW "LiteLLM_Config" AS SELECT 'probe'::text AS param_name, interrupt_read() AS param_value"#),
    ]).await;
    let error = run_migrations(
        &database.handle,
        &migration_config(true),
        Some(&SecretString::from("current")),
    )
    .await
    .unwrap_err();
    let DatabaseStepError::StoredValues { source } = error else {
        panic!("expected an interrupted read");
    };
    let MigrationError::Read(driver) = &source.0.cause else {
        panic!("expected a database read failure");
    };
    assert_eq!(driver.code().unwrap().code(), "57014");
    database.close().await;
}

#[tokio::test]
async fn raised_timeout_text_is_not_a_migration_deadline() {
    let database = ConfigDatabase::open(vec![
        String::from("CREATE FUNCTION fail_read() RETURNS jsonb LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'canceling statement due to statement timeout' USING ERRCODE = '57014'; END $$"),
        String::from(r#"CREATE VIEW "LiteLLM_Config" AS SELECT 'probe'::text AS param_name, fail_read() AS param_value"#),
    ]).await;
    let error = run_migrations(
        &database.handle,
        &migration_config(true),
        Some(&SecretString::from("current")),
    )
    .await
    .unwrap_err();
    let DatabaseStepError::StoredValues { source } = error else {
        panic!("expected a database read failure");
    };
    assert_eq!(source.0.message, "the database read failed");
    database.close().await;
}

#[tokio::test]
async fn translated_statement_timeout_obeys_the_migration_outage_policy() {
    let database = ConfigDatabase::open(vec![
        String::from("CREATE FUNCTION translated_read() RETURNS jsonb LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(15); RETURN NULL; EXCEPTION WHEN query_canceled THEN RAISE EXCEPTION 'tiempo de espera agotado' USING ERRCODE = '57014'; END $$"),
        String::from(r#"CREATE VIEW "LiteLLM_Config" AS SELECT 'probe'::text AS param_name, translated_read() AS param_value"#),
    ]).await;
    let outcome = run_migrations(
        &database.handle,
        &migration_config(true),
        Some(&SecretString::from("current")),
    )
    .await
    .unwrap();
    let Some(MigrationOutcome::Failed(failure)) = outcome.map(reported) else {
        panic!("expected a tolerated timeout");
    };
    assert!(failure.message.contains("operation timed out"));
    let MigrationError::Read(driver) = failure.cause else {
        panic!("expected a read failure");
    };
    assert_eq!(
        driver.as_db_error().unwrap().message(),
        "tiempo de espera agotado"
    );
    database.close().await;
}

#[tokio::test]
async fn rotation_discards_the_session_on_a_client_read_deadline() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let client = database.handle.store.session().await.unwrap();
    // Queue a query ahead of BEGIN so the server has not applied the local timeout yet.
    let queued = Box::pin(client.batch_execute("SELECT pg_sleep(13)"));
    assert!(queued.now_or_never().is_none());
    drop(client);
    let key = SecretString::from("current");
    let outcome = run_migrations(&database.handle, &migration_config(true), Some(&key))
        .await
        .unwrap();
    let Some(RotationOutcome::TimedOut(deadline)) = outcome else {
        panic!("expected a client read timeout");
    };
    assert!(matches!(deadline.operation, Operation::Read));
    assert_eq!(deadline.limit, Duration::from_secs(10));
    assert!(
        deadline
            .source()
            .unwrap()
            .downcast_ref::<Elapsed>()
            .is_some()
    );
    assert_eq!(database.pool.status().size, 0);
    database.close().await;
}

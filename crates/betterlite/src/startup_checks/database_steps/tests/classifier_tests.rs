use std::io;
use std::str::from_utf8;

use betterlite_db::database_reencryption::MigrationError;
use betterlite_db::database_refresh::native::{
    NativePoolError, migration_from_session_error, migration_is_transport_error,
    recovery_is_transport_error,
};
use betterlite_db::database_tls::options::ConnectionOptionsError;
use betterlite_db::database_tls::translation::TranslateError;
use betterlite_db::database_url_policy::url_codec::UrlSplitError;
use betterlite_db::db_lifecycle::DatabaseFailure as _;
use betterlite_db::encryption_scan::ScanError;
use betterlite_db::migration_ledger::baseline::BaselineError;
use betterlite_db::migration_ledger::budget::BudgetError;
use betterlite_db::migration_ledger::connection::ConnectionError;
use betterlite_db::migration_ledger::inert::InertError;
use betterlite_db::migration_ledger::lock::LockError;
use betterlite_db::migration_ledger::recovery::RecoveryError as LedgerRecoveryError;
use betterlite_db::migration_recovery::{RecoveryError, StepCause};
use betterlite_db::postgres_store::diagnostics::{DriverError, PoolFailure};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::worker_heartbeat::HostnameError;
use betterlite_secrets::error::SecretError;
use betterlite_server_ops::database_startup::serving::StartupError;
use betterlite_test_ports::refused_port::RefusedPort;
use deadpool_postgres::{BuildError, PoolError, TimeoutType};
use tokio_postgres::NoTls;
use tokio_postgres::error::SqlState;

use super::super::lifecycle::LifecycleDatabaseError;
use super::ConfigDatabase;

async fn raise_error(store: &PostgresStore, code: &str) -> tokio_postgres::Error {
    let session = store.session().await.unwrap();
    let sql = format!("DO $$ BEGIN RAISE EXCEPTION 'probe' USING ERRCODE = '{code}'; END $$");
    session.batch_execute(&sql).await.unwrap_err()
}

async fn refused_port_error() -> tokio_postgres::Error {
    let refused = RefusedPort::bind().unwrap();
    let config = format!(
        "host=127.0.0.1 port={} user=missing connect_timeout=2",
        refused.address.port()
    );
    tokio_postgres::connect(&config, NoTls).await.unwrap_err()
}

fn config_parse_error() -> tokio_postgres::Error {
    "bogus_option=1"
        .parse::<tokio_postgres::Config>()
        .unwrap_err()
}

fn pool_failure(driver: PoolError) -> PoolFailure {
    PoolFailure { driver }
}

fn db_pool_error(driver: PoolError) -> DbError {
    DbError::Pool {
        source: pool_failure(driver),
    }
}

fn pgbouncer_flag() -> ConnectionOptionsError {
    ConnectionOptionsError::PgbouncerFlag {
        value: String::from("maybe"),
    }
}

fn sql_state_error(code: &str) -> DbError {
    DbError::SqlState {
        code: SqlState::from_code(code),
        constraint: None,
        source: DriverError {
            driver: config_parse_error(),
        },
    }
}

fn assert_native_pool(error: NativePoolError, expected: bool) {
    assert_eq!(error.is_connection_failure(), expected);
}

fn assert_open_pool(driver: PoolError, expected: bool) {
    assert_native_pool(NativePoolError::Open { source: driver }, expected);
}

fn assert_query(error: tokio_postgres::Error, expected: bool) {
    assert_native_pool(NativePoolError::Query { source: error }, expected);
}

#[test]
fn native_pool_errors_without_database_follow_policy() {
    assert_native_pool(
        NativePoolError::Options {
            source: pgbouncer_flag(),
        },
        false,
    );
    assert_native_pool(
        NativePoolError::Build {
            source: BuildError::NoRuntimeSpecified,
        },
        false,
    );
    assert_native_pool(NativePoolError::Timeout, true);
    assert_open_pool(PoolError::Closed, true);
    assert_open_pool(PoolError::Timeout(TimeoutType::Wait), true);
    assert_open_pool(PoolError::NoRuntimeSpecified, false);
    assert_open_pool(PoolError::Backend(config_parse_error()), false);
    assert_query(config_parse_error(), false);
}

#[tokio::test]
async fn native_pool_errors_detect_database_transport_failures() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let store = &database.handle.store;
    let transported = raise_error(store, "08006").await;
    let permanent = raise_error(store, "42P01").await;
    assert_open_pool(PoolError::Backend(transported), true);
    assert_open_pool(PoolError::Backend(permanent), false);
    assert_query(raise_error(store, "08006").await, true);
    assert_query(raise_error(store, "42P01").await, false);
    assert_query(refused_port_error().await, true);
    database.close().await;
}

fn assert_recovery_policy(errors: &[RecoveryError], expected: bool) {
    for error in errors {
        assert_eq!(recovery_is_transport_error(error), expected, "{error:?}");
    }
}

fn permanent_url_errors() -> Vec<RecoveryError> {
    vec![
        RecoveryError::DatabaseUrlRequired,
        RecoveryError::DbPushRequested,
        RecoveryError::Url {
            source: UrlSplitError::InvalidIpv6Url,
        },
        RecoveryError::Translation {
            source: TranslateError::MalformedPort {
                value: String::from("x"),
            },
        },
        RecoveryError::ConnectionOptions {
            source: pgbouncer_flag(),
        },
        RecoveryError::Connection {
            source: ConnectionError::Options {
                source: pgbouncer_flag(),
            },
        },
        RecoveryError::Connection {
            source: ConnectionError::Pool {
                source: BuildError::NoRuntimeSpecified,
            },
        },
        RecoveryError::DeployConnection {
            source: PoolError::NoRuntimeSpecified,
        },
        RecoveryError::Pool {
            source: BuildError::NoRuntimeSpecified,
        },
        RecoveryError::DeployTimeout,
    ]
}

fn permanent_ledger_errors() -> Vec<RecoveryError> {
    vec![
        RecoveryError::Lock(LockError::PrismaLockTimeout),
        RecoveryError::Ledger(LedgerRecoveryError::CompletionMismatch),
        RecoveryError::Inert(InertError::RollbackMismatch),
        RecoveryError::Baseline(BaselineError::CustomHistory),
        RecoveryError::Budget(BudgetError::ContentionExhausted),
        RecoveryError::UnverifiedCompletion {
            message: String::from("x"),
        },
        RecoveryError::AttemptsExhausted {
            message: String::from("x"),
        },
    ]
}

#[test]
fn recovery_setup_errors_are_permanent() {
    let mut errors = permanent_url_errors();
    errors.extend(permanent_ledger_errors());
    assert_recovery_policy(&errors, false);
}

async fn recovery_open_transport_errors(store: &PostgresStore) -> Vec<RecoveryError> {
    vec![
        RecoveryError::Connection {
            source: ConnectionError::Open {
                source: PoolError::Closed,
            },
        },
        RecoveryError::Connection {
            source: ConnectionError::Open {
                source: PoolError::Timeout(TimeoutType::Create),
            },
        },
        RecoveryError::Connection {
            source: ConnectionError::Open {
                source: PoolError::Backend(raise_error(store, "08006").await),
            },
        },
        RecoveryError::DeployConnection {
            source: PoolError::Closed,
        },
        RecoveryError::DeployConnection {
            source: PoolError::Timeout(TimeoutType::Wait),
        },
        RecoveryError::DeployConnection {
            source: PoolError::Backend(raise_error(store, "08006").await),
        },
        RecoveryError::Database {
            source: raise_error(store, "08006").await,
        },
    ]
}

async fn recovery_step_transport_errors(store: &PostgresStore) -> Vec<RecoveryError> {
    vec![
        RecoveryError::QueryTimeout { seconds: 5 },
        RecoveryError::InsufficientPrivileges {
            message: String::from("x"),
            source: StepCause::Database(raise_error(store, "08006").await),
        },
        RecoveryError::ManualIntervention {
            message: String::from("x"),
            source: StepCause::Database(refused_port_error().await),
        },
    ]
}

async fn recovery_transport_errors(store: &PostgresStore) -> Vec<RecoveryError> {
    let mut errors = recovery_open_transport_errors(store).await;
    errors.extend(recovery_step_transport_errors(store).await);
    errors
}

async fn recovery_permanent_database_errors(store: &PostgresStore) -> Vec<RecoveryError> {
    vec![
        RecoveryError::Connection {
            source: ConnectionError::Open {
                source: PoolError::Backend(raise_error(store, "42P01").await),
            },
        },
        RecoveryError::DeployConnection {
            source: PoolError::Backend(raise_error(store, "42P01").await),
        },
        RecoveryError::Database {
            source: raise_error(store, "42P01").await,
        },
        RecoveryError::InsufficientPrivileges {
            message: String::from("x"),
            source: StepCause::Database(raise_error(store, "42P01").await),
        },
        RecoveryError::ManualIntervention {
            message: String::from("x"),
            source: StepCause::Utf8(from_utf8(&[0xff]).unwrap_err()),
        },
    ]
}

#[tokio::test]
async fn recovery_database_errors_follow_transport_policy() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let store = &database.handle.store;
    let transport_errors = recovery_transport_errors(store).await;
    assert_recovery_policy(&transport_errors, true);
    let permanent_errors = recovery_permanent_database_errors(store).await;
    assert_recovery_policy(&permanent_errors, false);
    database.close().await;
}

fn assert_migration_policy(error: MigrationError, expected: bool) {
    let actual = migration_is_transport_error(&error);
    assert_eq!(actual, expected, "{error:?}");
}

fn invalid_row(source: Option<tokio_postgres::Error>) -> MigrationError {
    MigrationError::InvalidRow {
        table: String::from("LiteLLM_Config"),
        column: String::from("param_value"),
        source,
    }
}

fn assert_connect_pool(driver: PoolError, expected: bool) {
    let error = MigrationError::Connect(pool_failure(driver));
    assert_migration_policy(error, expected);
}

#[test]
fn migration_pool_and_value_errors_follow_policy() {
    assert_connect_pool(PoolError::Closed, true);
    assert_connect_pool(PoolError::Timeout(TimeoutType::Wait), true);
    assert_connect_pool(PoolError::NoRuntimeSpecified, false);
    assert_connect_pool(PoolError::Backend(config_parse_error()), false);
    assert_migration_policy(MigrationError::Decode(ScanError::CounterOverflow), false);
    assert_migration_policy(MigrationError::NotText, false);
    assert_migration_policy(MigrationError::Encrypt(SecretError::MissingKey), false);
    let json_error = serde_json::from_str::<u32>("not-a-number").unwrap_err();
    assert_migration_policy(MigrationError::Json(json_error), false);
    let logger_error = io::Error::other(String::from("probe"));
    assert_migration_policy(MigrationError::Logger(logger_error), false);
    assert_migration_policy(MigrationError::Unrebuildable, false);
}

#[tokio::test]
async fn migration_database_errors_follow_transport_policy() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let store = &database.handle.store;
    let read_transport = raise_error(store, "08006").await;
    assert_migration_policy(MigrationError::Read(read_transport), true);
    let read_permanent = raise_error(store, "42P01").await;
    assert_migration_policy(MigrationError::Read(read_permanent), false);
    let write_transport = raise_error(store, "08006").await;
    assert_migration_policy(MigrationError::Write(write_transport), true);
    let write_permanent = raise_error(store, "42P01").await;
    assert_migration_policy(MigrationError::Write(write_permanent), false);
    let row_transport = raise_error(store, "08006").await;
    assert_migration_policy(invalid_row(Some(row_transport)), true);
    let row_permanent = raise_error(store, "42P01").await;
    assert_migration_policy(invalid_row(Some(row_permanent)), false);
    assert_migration_policy(invalid_row(None), false);
    let connect_transport = raise_error(store, "08006").await;
    assert_connect_pool(PoolError::Backend(connect_transport), true);
    let connect_permanent = raise_error(store, "42P01").await;
    assert_connect_pool(PoolError::Backend(connect_permanent), false);
    database.close().await;
}

fn assert_session_transport(error: DbError) {
    let converted = migration_from_session_error(error).unwrap();
    assert!(matches!(converted, MigrationError::Connect(_)));
}

#[test]
fn session_transport_failures_become_connect_errors() {
    assert_session_transport(DbError::NoDbConnected);
    assert_session_transport(db_pool_error(PoolError::Closed));
    assert_session_transport(db_pool_error(PoolError::Timeout(TimeoutType::Create)));
    assert_session_transport(sql_state_error("08006"));
    let no_runtime = db_pool_error(PoolError::NoRuntimeSpecified);
    let error = migration_from_session_error(no_runtime).unwrap_err();
    assert!(matches!(error, DbError::Pool { .. }));
    let permanent = sql_state_error("42P01");
    let error = migration_from_session_error(permanent).unwrap_err();
    assert!(matches!(error, DbError::SqlState { .. }));
    let unique = DbError::UniqueViolation {
        constraint: None,
        source: DriverError {
            driver: config_parse_error(),
        },
    };
    let error = migration_from_session_error(unique).unwrap_err();
    assert!(matches!(error, DbError::UniqueViolation { .. }));
    let created = migration_from_session_error(DbError::CreateNull).unwrap_err();
    assert!(matches!(created, DbError::CreateNull));
}

#[tokio::test]
async fn session_backend_transport_failure_becomes_connect_error() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let store = &database.handle.store;
    let transport = DbError::Backend {
        source: DriverError {
            driver: raise_error(store, "08006").await,
        },
    };
    let converted = migration_from_session_error(transport).unwrap();
    assert!(matches!(converted, MigrationError::Connect(_)));
    let permanent = DbError::Backend {
        source: DriverError {
            driver: raise_error(store, "42P01").await,
        },
    };
    let error = migration_from_session_error(permanent).unwrap_err();
    assert!(matches!(error, DbError::Backend { .. }));
    database.close().await;
}

fn assert_startup_policy(error: StartupError, expected: bool) {
    assert_eq!(error.is_connection_failure(), expected);
}

#[test]
fn startup_error_policy_delegates_to_causes() {
    let transport = StartupError::Unrecoverable {
        source: RecoveryError::QueryTimeout { seconds: 5 },
    };
    assert_startup_policy(transport, true);
    let permanent = StartupError::Unrecoverable {
        source: RecoveryError::DatabaseUrlRequired,
    };
    assert_startup_policy(permanent, false);
    assert_startup_policy(
        StartupError::Pool {
            source: NativePoolError::Timeout,
        },
        true,
    );
    let pool_setup = StartupError::Pool {
        source: NativePoolError::Options {
            source: pgbouncer_flag(),
        },
    };
    assert_startup_policy(pool_setup, false);
    assert_startup_policy(StartupError::SetupFailed, false);
    let heartbeat = StartupError::Heartbeat {
        source: HostnameError::Provider,
    };
    assert_startup_policy(heartbeat, false);
}

fn assert_lifecycle_policy(error: LifecycleDatabaseError, expected: bool) {
    assert_eq!(error.is_connection_failure(), expected);
}

#[test]
fn lifecycle_database_errors_follow_transport_policy() {
    assert_lifecycle_policy(LifecycleDatabaseError::Timeout, true);
    let no_db = LifecycleDatabaseError::Database {
        source: DbError::NoDbConnected,
    };
    assert_lifecycle_policy(no_db, true);
    let closed = LifecycleDatabaseError::Database {
        source: db_pool_error(PoolError::Closed),
    };
    assert_lifecycle_policy(closed, true);
    let no_runtime = LifecycleDatabaseError::Database {
        source: db_pool_error(PoolError::NoRuntimeSpecified),
    };
    assert_lifecycle_policy(no_runtime, false);
    let transport = LifecycleDatabaseError::Database {
        source: sql_state_error("08006"),
    };
    assert_lifecycle_policy(transport, true);
    let permanent = LifecycleDatabaseError::Database {
        source: sql_state_error("42P01"),
    };
    assert_lifecycle_policy(permanent, false);
    let backend = LifecycleDatabaseError::Database {
        source: DbError::Backend {
            source: DriverError {
                driver: config_parse_error(),
            },
        },
    };
    assert_lifecycle_policy(backend, false);
}

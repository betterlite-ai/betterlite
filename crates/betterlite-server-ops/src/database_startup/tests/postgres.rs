use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::database_startup::startup::{StartupSettings, StartupSwitch};
use betterlite_db::database_refresh::handle::{PoolHandle as _, PoolProvider as _, PoolTransport};
use betterlite_db::database_refresh::native::{NativePool, NativePoolError, NativePoolProvider};
use betterlite_db::database_refresh::native_recreate::NativePoolRecreate as _;
use betterlite_db::migration_deploy::catalog::Migration;
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::request_log_index_catalog::definitions::REQUEST_LOG_INDEXES;
use betterlite_db::worker_heartbeat::HeartbeatDatabase as _;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_postgres::types::{FromSql, ToSql};
use tokio_postgres::{Config, NoTls};

use crate::database_startup::heartbeat::PooledHeartbeat;

const TEST_TIMEOUT: Duration = Duration::from_secs(240);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const LOCK_TIMEOUT: Duration = Duration::from_secs(120);
const DEPLOY_TIMEOUT: Duration = Duration::from_secs(120);

// The retry pauses are not under test here, and a fixed zero keeps the ledger ids and passes reproducible
pub(crate) struct NoJitter;

impl JitterSource for NoJitter {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[derive(Clone)]
pub(crate) struct SchemaDatabase {
    pub(crate) pool: Pool,
    pub(crate) url: SecretString,
    pub(crate) schema: String,
}

impl SchemaDatabase {
    pub(crate) fn settings(&self) -> StartupSettings {
        StartupSettings {
            updates_enabled: StartupSwitch(true),
            database_url: Some(self.url.clone()),
            direct_url: None,
            use_v2_migration_resolver: StartupSwitch(true),
            use_prisma_db_push: StartupSwitch(false),
            set_replica_identity_full: StartupSwitch(false),
            command_timeout: COMMAND_TIMEOUT,
            lock_timeout: LOCK_TIMEOUT,
            deploy_timeout: DEPLOY_TIMEOUT,
            bootstrap_inputs: Vec::new(),
        }
    }
}

pub(crate) struct LedgerRow {
    pub(crate) name: String,
    pub(crate) checksum: String,
    pub(crate) finished: bool,
    pub(crate) rolled_back: bool,
    pub(crate) logs: Option<String>,
}

pub(crate) async fn with_schema<F, Fut>(test: F)
where
    F: FnOnce(SchemaDatabase) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (database, fixture) = provision().await;
    let pool = database.pool.clone();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        timeout(TEST_TIMEOUT, test(database))
            .await
            .expect("the test deadline");
    });
    let outcome = tasks.join_next().await.expect("the test task");
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
    outcome.expect("the test task joins");
}

async fn provision() -> (SchemaDatabase, PostgresFixture) {
    let configured = Environment::parse_from(["database-startup-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(configured.as_ref(), Vec::new())
        .resolve()
        .await
        .expect("the Postgres fixture is available");
    let config: Config = fixture
        .options
        .url
        .expose_secret()
        .parse()
        .expect("the fixture URL parses");
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(4)
        .build()
        .expect("the fixture pool builds");
    let database = SchemaDatabase {
        pool,
        url: SecretString::from(fixture.options.url.expose_secret().to_owned()),
        schema: "public".to_owned(),
    };
    (database, fixture)
}

pub(crate) fn migration(name: &str, sql: &str) -> Migration {
    Migration {
        name: name.to_owned(),
        checksum: hex::encode(Sha256::digest(sql.as_bytes())),
        sql: sql.as_bytes().to_vec(),
    }
}

// The schema-qualified name a fixture query addresses, with the quoting PostgreSQL needs.
fn qualified(database: &SchemaDatabase, name: &str) -> String {
    format!("\"{}\".\"{name}\"", database.schema.replace('"', "\"\""))
}

pub(crate) async fn scalar<T>(
    database: &SchemaDatabase,
    statement: &str,
    params: &[&(dyn ToSql + Sync)],
) -> T
where
    T: for<'row> FromSql<'row>,
{
    database
        .pool
        .get()
        .await
        .expect("a fixture connection")
        .query_one(statement, params)
        .await
        .expect("the scalar query runs")
        .get(0)
}

// The request-log indexes the catalog promises, sorted so a missing one shows in the diff.
pub(crate) fn catalog_request_log_indexes() -> Vec<String> {
    let mut names: Vec<String> = REQUEST_LOG_INDEXES
        .iter()
        .map(|index| index.name.to_owned())
        .collect();
    names.sort();
    names
}

// The request-log indexes this schema actually carries, sorted to compare against the catalog.
pub(crate) async fn present_request_log_indexes(database: &SchemaDatabase) -> Vec<String> {
    let names: Vec<&str> = REQUEST_LOG_INDEXES.iter().map(|index| index.name).collect();
    let client = database.pool.get().await.expect("a fixture connection");
    let mut present: Vec<String> = client
        .query(
            "SELECT indexname::text FROM pg_indexes \
             WHERE schemaname = $1 AND indexname::text = ANY($2)",
            &[&database.schema, &names],
        )
        .await
        .expect("the index catalog reads")
        .iter()
        .map(|row| row.get(0))
        .collect();
    present.sort();
    present
}

pub(crate) async fn ledger_rows(database: &SchemaDatabase) -> Vec<LedgerRow> {
    let table = qualified(database, "_prisma_migrations");
    let client = database.pool.get().await.expect("a fixture connection");
    let rows = client
        .query(
            &format!(
                "SELECT migration_name, checksum, finished_at IS NOT NULL, \
                 rolled_back_at IS NOT NULL, logs FROM {table} ORDER BY migration_name"
            ),
            &[],
        )
        .await
        .expect("the migration ledger reads");
    rows.into_iter()
        .map(|row| LedgerRow {
            name: row.get(0),
            checksum: row.get(1),
            finished: row.get(2),
            rolled_back: row.get(3),
            logs: row.get(4),
        })
        .collect()
}

pub(crate) async fn table_exists(database: &SchemaDatabase, name: &str) -> bool {
    let table = qualified(database, name);
    scalar(database, "SELECT to_regclass($1) IS NOT NULL", &[&table]).await
}

pub(crate) async fn row_count(database: &SchemaDatabase, table: &str) -> i64 {
    let target = qualified(database, table);
    scalar(database, &format!("SELECT count(*) FROM {target}"), &[]).await
}

fn native_url(raw: &str) -> SecretString {
    let separator = if raw.contains('?') { '&' } else { '?' };
    SecretString::from(format!("{raw}{separator}sslmode=disable"))
}

async fn create_heartbeat_table(database: &SchemaDatabase) {
    let setup = database.pool.get().await.expect("a fixture connection");
    setup
        .batch_execute(
            r#"CREATE TABLE "LiteLLM_ProxyWorkerHeartbeat" (worker_id TEXT PRIMARY KEY, hostname TEXT, last_heartbeat_at TIMESTAMP)"#,
        )
        .await
        .expect("the heartbeat table is created");
    drop(setup);
}

async fn session_backend_pid(pool: &NativePool) -> i32 {
    let session = pool.session().await.expect("the session opens");
    let pid: i32 = session
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .expect("the backend pid query runs")
        .get(0);
    drop(session);
    pid
}

fn heartbeat_pool(database: &SchemaDatabase) -> (Arc<NativePool>, PooledHeartbeat) {
    let url = native_url(database.url.expose_secret());
    let pool = Arc::new(
        NativePoolProvider
            .build(&url, Some(&PoolTransport { max_size: Some(1) }))
            .expect("the native pool builds"),
    );
    let heartbeat = PooledHeartbeat {
        pool: Arc::clone(&pool),
    };
    (pool, heartbeat)
}

async fn heartbeat_pid(
    heartbeat: &PooledHeartbeat,
    pool: &NativePool,
    worker_id: &str,
    hostname: &str,
) -> i32 {
    heartbeat
        .upsert(worker_id, hostname)
        .await
        .expect("the heartbeat lands");
    session_backend_pid(pool).await
}

async fn heartbeat_count(database: &SchemaDatabase, statement: &str) -> i64 {
    scalar(database, statement, &[]).await
}

#[tokio::test]
async fn pooled_heartbeat_beats_on_a_fresh_session_after_a_recreate() {
    with_schema(|database| async move {
        create_heartbeat_table(&database).await;
        let (pool, heartbeat) = heartbeat_pool(&database);
        let first_pid = heartbeat_pid(&heartbeat, &pool, "worker-a", "host-a").await;
        assert!(pool.recreate_locked(None).await.unwrap());
        let second_pid = heartbeat_pid(&heartbeat, &pool, "worker-b", "host-b").await;
        assert_ne!(first_pid, second_pid);
        let present = heartbeat_count(
            &database,
            r#"SELECT count(*) FROM "LiteLLM_ProxyWorkerHeartbeat" WHERE worker_id IN ('worker-a', 'worker-b')"#,
        )
        .await;
        assert_eq!(present, 2);
        heartbeat
            .prune(3600.0)
            .await
            .expect("the stale heartbeat prune runs");
        let live = heartbeat
            .count_live_workers(180.0)
            .await
            .expect("the live worker count runs");
        assert_eq!(live, vec![Some(2_i32)]);
        heartbeat
            .deregister("worker-a")
            .await
            .expect("the worker deregisters");
        let remaining = heartbeat_count(
            &database,
            r#"SELECT count(*) FROM "LiteLLM_ProxyWorkerHeartbeat""#,
        )
        .await;
        assert_eq!(remaining, 1);
        drop(heartbeat);
        pool.close();
    })
    .await;
}

async fn blocked_heartbeat_times_out(
    database: &SchemaDatabase,
    pool: &NativePool,
    heartbeat: &PooledHeartbeat,
) {
    let mut blocker = database.pool.get().await.expect("a blocking connection");
    let tx = blocker
        .transaction()
        .await
        .expect("the blocking transaction");
    tx.batch_execute(r#"LOCK TABLE "LiteLLM_ProxyWorkerHeartbeat" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .expect("the heartbeat table locks");
    let outcome = timeout(
        Duration::from_secs(10),
        heartbeat.upsert("worker-blocked", "host-blocked"),
    )
    .await
    .expect("the heartbeat times out at its deadline");
    assert!(matches!(outcome, Err(NativePoolError::Timeout)));
    let fresh_pid = fresh_session_pid(pool).await;
    assert!(fresh_pid > 0_i32);
    tx.rollback()
        .await
        .expect("the blocking transaction rolls back");
    drop(blocker);
}

async fn fresh_session_pid(pool: &NativePool) -> i32 {
    timeout(Duration::from_secs(2), session_backend_pid(pool))
        .await
        .expect("the one-session pool answers after the blocked heartbeat times out")
}

#[tokio::test]
async fn pooled_heartbeat_discards_a_blocked_session_before_the_next_checkout() {
    with_schema(|database| async move {
        create_heartbeat_table(&database).await;
        let (pool, heartbeat) = heartbeat_pool(&database);
        blocked_heartbeat_times_out(&database, &pool, &heartbeat).await;
        drop(heartbeat);
        pool.close();
    })
    .await;
}

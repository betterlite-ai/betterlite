#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::migrations::RotationOutcome;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::clock::{ReconnectClock, SystemClock};
use betterlite_db::auth_reconnect::serving::{ReaderRecreate, ServingEngine, ServingReconnect};
use betterlite_db::auth_reconnect::settings::ReconnectSettings;
use betterlite_db::database_reencryption::outcome::{MigrationOutcome, NothingToMigrate};
use betterlite_db::database_refresh::handle::{PoolHandle as _, PoolProvider as _, PoolTransport};
use betterlite_db::database_refresh::native::{NativePool, NativePoolProvider};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::database_startup::refresh::{
    CredentialError, CredentialRefresh, PoolCredentials, PoolSide, ReaderOpening, RecreateFuture,
    RefreshFuture,
};
use betterlite_server_ops::database_startup::serving::{Startup, StartupOutcome};
use betterlite_server_ops::database_startup::state::DatabaseState;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::{JoinSet, yield_now};
use tokio_postgres::types::{FromSql, ToSql};
use tokio_postgres::{Config as PgConfig, NoTls};

use self::lifecycle_tests::Reporter;
use super::lifecycle::LifecycleInputs;
use super::{
    DatabaseStepError, OpenDatabase, migrate_agent_grants, migrate_passwords, open_database,
    run_migrations,
};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::AgentGrantMigration;
use crate::proxy_state::ProxyState;

mod classifier_tests;
mod heartbeat_tests;
mod lifecycle_tests;
mod migrations_tests;
mod passwords_tests;
mod redis_fallback_tests;
mod redis_tests;
mod settings_tests;
pub(super) mod support;

const ALPHA_ENTRY: &str = r#"{"agent_name":"alpha","agent_card_params":{"model":"gpt-4o"}}"#;
const ALPHA_STABLE: &str = "8ed3f6ad685b959ead7022518e1af76cd816f8e8ec7ccdda1ed4018e8f2223f8";
const ALPHA_LEGACY: &str = "00afdb1e315efd7d8d96382f3925c7d46dee40711cffe80449b0dcb21f731322";
const CONFIG_TABLE: &str = r#"CREATE TABLE "LiteLLM_Config" (
    param_name TEXT NOT NULL,
    param_value JSONB,
    CONSTRAINT "LiteLLM_Config_pkey" PRIMARY KEY (param_name)
);"#;
const INSERT_USER: &str =
    r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "password") VALUES ($1, $2)"#;
const SELECT_USER_PASSWORD: &str =
    r#"SELECT "password" FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#;
const INSERT_PERMISSION: &str =
    r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, agents) VALUES ($1, $2)"#;
const SELECT_PERMISSION_AGENTS: &str =
    r#"SELECT agents FROM "LiteLLM_ObjectPermissionTable" WHERE object_permission_id = $1"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[derive(Default)]
pub(super) struct CountingRefresh {
    pub(super) starts: AtomicUsize,
    pub(super) stops: AtomicUsize,
    pub(super) recreates: AtomicUsize,
}

impl CredentialRefresh for CountingRefresh {
    fn start(&self) {
        self.starts.fetch_add(1, Ordering::SeqCst);
    }

    fn stop(&self) -> RefreshFuture<'_> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn recreate(&self) -> RecreateFuture<'_> {
        self.recreates.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

// Every pool start opens gets the one counting refresh, and a reader opens on its configured URL.
struct CountingCredentials(Arc<CountingRefresh>);

impl PoolCredentials for CountingCredentials {
    fn reader_url(&self, configured: &SecretString) -> Result<ReaderOpening, CredentialError> {
        Ok(ReaderOpening {
            url: configured.clone(),
            iam_endpoint: None,
            token_label: None,
        })
    }

    fn refresh(
        &self,
        _pool: Arc<NativePool>,
        _url: SecretString,
        _side: PoolSide,
    ) -> Arc<dyn CredentialRefresh> {
        Arc::<CountingRefresh>::clone(&self.0)
    }
}

pub(super) struct ConfigDatabase {
    fixture: PostgresFixture,
    pool: Pool,
    pub(super) serving: Arc<NativePool>,
    pub(super) handle: DatabaseHandle,
    pub(super) url: SecretString,
}

impl ConfigDatabase {
    pub(super) async fn open(statements: Vec<String>) -> Self {
        let fixture = provision_fixture(statements).await;
        let serving = native_pool(fixture.options.url.expose_secret(), 2);
        let pool = serving.store().pool.expect("the native pool keeps a pool");
        let handle = DatabaseHandle {
            store: Arc::new(serving.store()),
            reader: Arc::new(serving.store()),
            availability: Arc::new(Availability::default()),
            reconnect: None,
        };
        Self {
            url: native_url(fixture.options.url.expose_secret()),
            fixture,
            pool,
            serving,
            handle,
        }
    }

    pub(super) async fn close(self) {
        let Self {
            fixture,
            pool,
            serving,
            handle,
            ..
        } = self;
        drop(handle);
        drop(serving);
        pool.close();
        yield_now().await;
        fixture.close_async().await.unwrap();
    }
}

fn native_url(raw: &str) -> SecretString {
    let separator = if raw.contains('?') { '&' } else { '?' };
    SecretString::from(format!("{raw}{separator}sslmode=disable"))
}

fn native_pool(raw: &str, max_size: usize) -> Arc<NativePool> {
    let url = native_url(raw);
    Arc::new(
        NativePoolProvider
            .build(
                &url,
                Some(&PoolTransport {
                    max_size: Some(max_size),
                }),
            )
            .expect("the native pool builds"),
    )
}

pub(super) fn unreachable_pool() -> Arc<NativePool> {
    let pool = native_pool("postgres://postgres:postgres@127.0.0.1:1/postgres", 1);
    pool.close();
    pool
}

pub(super) fn stalled_pool() -> Arc<NativePool> {
    // A pool with no checkout permits keeps probes waiting without network time.
    native_pool("postgres://postgres:postgres@127.0.0.1:5432/postgres", 0)
}

fn environment_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

pub(super) fn load_config(source: &str, pairs: &[(&str, &str)]) -> Config {
    let lookup = environment_map(pairs);
    ConfigLoader { lookup }.load(source).unwrap()
}

fn configured_url() -> Option<SecretString> {
    Environment::parse_from(["database-steps-tests"])
        .url
        .map(SecretString::from)
}

async fn provision_fixture(statements: Vec<String>) -> PostgresFixture {
    let configured = configured_url();
    PostgresFixture::provision_with_statements(configured.as_ref(), statements)
        .resolve()
        .await
        .unwrap()
}

pub(super) fn stalled_handle() -> DatabaseHandle {
    // A pool with no checkout permits keeps both probes waiting without network time.
    let pool = Pool::builder(Manager::new(PgConfig::new(), NoTls))
        .max_size(0)
        .build()
        .unwrap();
    let store = Arc::new(PostgresStore { pool: Some(pool) });
    DatabaseHandle {
        reader: Arc::clone(&store),
        store,
        availability: Arc::new(Availability::default()),
        reconnect: None,
    }
}

// the URL only has to be set: a serving pool recreate keeps its own connection settings
pub(super) fn serving_reconnect(
    pool: &Arc<NativePool>,
    availability: &Arc<Availability>,
    settings: ReconnectSettings,
    clock: Arc<dyn ReconnectClock>,
    reader: Option<Arc<dyn ReaderRecreate>>,
) -> Arc<ServingReconnect> {
    let engine = ServingEngine {
        pool: Arc::clone(pool),
        availability: Arc::clone(availability),
        reader,
    };
    let url = SecretString::from("postgres://localhost/writer");
    Arc::new(ServingReconnect::new(engine, settings, clock, Some(url)))
}

pub(super) fn lifecycle_inputs() -> LifecycleInputs {
    let clock: Arc<dyn ReconnectClock> = Arc::new(SystemClock);
    LifecycleInputs {
        clock,
        reporter: Arc::new(Reporter::default()),
        health_check_disabled: false,
        reader: None,
        writer_generation: None,
        reader_generation: None,
        state: Arc::new(ProxyState::default()),
    }
}

async fn open_fixture(
    credentials: Option<Arc<dyn PoolCredentials>>,
) -> (PostgresFixture, OpenDatabase) {
    let fixture = provision_fixture(Vec::new()).await;
    let environment = environment_map(&[("DATABASE_URL", fixture.options.url.expose_secret())]);
    let config = load_config("", &[]);
    let availability = Arc::new(Availability::default());
    let opened = open_database(
        &config,
        &environment,
        credentials,
        availability,
        lifecycle_inputs(),
    )
    .await
    .unwrap()
    .expect("the database opens");
    (fixture, opened)
}

// open_database over a writer fixture and the replica URL the reader pool opens from; an empty URL opens none
async fn open_with_replica(writer: &PostgresFixture, replica_url: &str) -> OpenDatabase {
    let environment = environment_map(&[
        ("DATABASE_URL", writer.options.url.expose_secret()),
        ("DATABASE_URL_READ_REPLICA", replica_url),
    ]);
    open_database(
        &load_config("", &[]),
        &environment,
        None,
        Arc::new(Availability::default()),
        lifecycle_inputs(),
    )
    .await
    .unwrap()
    .expect("the database opens")
}

async fn close_opened(opened: OpenDatabase, fixture: PostgresFixture) {
    let OpenDatabase {
        running,
        handle,
        lifecycle,
        ..
    } = opened;
    lifecycle.stop().await;
    running.shutdown().await;
    drop(handle);
    yield_now().await;
    fixture.close_async().await.unwrap();
}

fn config_fixture_statements(general_settings: &str) -> Vec<String> {
    vec![
        CONFIG_TABLE.to_owned(),
        format!(
            r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES ('general_settings', '{general_settings}'::JSONB)"#
        ),
    ]
}

async fn config_database(general_settings: &str) -> ConfigDatabase {
    let statements = config_fixture_statements(general_settings);
    ConfigDatabase::open(statements).await
}

async fn execute_sql(store: &PostgresStore, sql: &str, params: &[&(dyn ToSql + Sync)]) {
    let session = store.session().await.unwrap();
    session.execute(sql, params).await.unwrap();
}

async fn seed_permission(store: &PostgresStore, id: &str, agent: &str) {
    let permission_id = id.to_owned();
    let agents = vec![agent.to_owned()];
    execute_sql(store, INSERT_PERMISSION, &[&permission_id, &agents]).await;
}

async fn query_value<T>(store: &PostgresStore, sql: &str, id: &str) -> T
where
    T: for<'row> FromSql<'row>,
{
    let session = store.session().await.unwrap();
    session.query_one(sql, &[&id]).await.unwrap().get(0)
}

async fn install_skip_update_trigger(store: &PostgresStore) {
    let session = store.session().await.unwrap();
    session
        .batch_execute(
            "CREATE OR REPLACE FUNCTION skip_p2_update() RETURNS trigger AS $$
BEGIN
    IF OLD.object_permission_id = 'p2' THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql",
        )
        .await
        .unwrap();
    session
        .batch_execute(
            r#"CREATE TRIGGER skip_p2_update_trigger BEFORE UPDATE ON "LiteLLM_ObjectPermissionTable" FOR EACH ROW EXECUTE FUNCTION skip_p2_update()"#,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn open_database_returns_none_without_database_url() {
    let config = load_config("", &[]);
    let availability = Arc::new(Availability::default());
    let empty = BTreeMap::new();
    let opened = open_database(
        &config,
        &empty,
        None,
        Arc::clone(&availability),
        lifecycle_inputs(),
    )
    .await
    .unwrap();
    assert!(opened.is_none());

    let direct = environment_map(&[("DIRECT_URL", "postgres://direct-host/direct-db")]);
    let direct_opened = open_database(
        &config,
        &direct,
        None,
        Arc::clone(&availability),
        lifecycle_inputs(),
    )
    .await
    .unwrap();
    assert!(direct_opened.is_none());

    let blank = environment_map(&[
        ("DATABASE_URL", ""),
        ("DIRECT_URL", "postgres://direct-host/direct-db"),
    ]);
    let blank_opened = open_database(
        &config,
        &blank,
        None,
        Arc::clone(&availability),
        lifecycle_inputs(),
    )
    .await
    .unwrap();
    assert!(blank_opened.is_none());
}

#[tokio::test]
async fn open_database_handle_reads_seeded_row() {
    let fixture = provision_fixture(Vec::new()).await;
    let environment = environment_map(&[("DATABASE_URL", fixture.options.url.expose_secret())]);
    let config = load_config("", &[]);
    let availability = Arc::new(Availability::default());
    let opened = open_database(
        &config,
        &environment,
        None,
        Arc::clone(&availability),
        lifecycle_inputs(),
    )
    .await
    .unwrap()
    .expect("the database opens");
    assert!(Arc::ptr_eq(&opened.handle.availability, &availability));
    let user = String::from("seeded-user");
    let session = opened.handle.store.session().await.unwrap();
    session
        .execute(
            r#"INSERT INTO "LiteLLM_UserTable" ("user_id") VALUES ($1)"#,
            &[&user],
        )
        .await
        .unwrap();
    drop(session);
    let reader = opened.handle.store.session().await.unwrap();
    let row = reader
        .query_one(
            r#"SELECT "user_id" FROM "LiteLLM_UserTable" WHERE "user_id" = 'seeded-user'"#,
            &[],
        )
        .await
        .unwrap();
    let stored: String = row.try_get(0).unwrap();
    assert_eq!(stored, "seeded-user");
    drop(reader);
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn running_stops_heartbeat_refresh_pool_once() {
    let refresh_impl = Arc::new(CountingRefresh::default());
    let counting = CountingCredentials(Arc::clone(&refresh_impl));
    let (fixture, opened) = open_fixture(Some(Arc::new(counting))).await;
    let OpenDatabase {
        mut running,
        handle,
        lifecycle,
        ..
    } = opened;
    lifecycle.stop().await;
    assert_eq!(refresh_impl.starts.load(Ordering::SeqCst), 1);
    assert!(running.heartbeat.is_some());
    assert!(running.startup.is_some());
    assert!(running.refresh.is_some());
    assert!(running.pool.is_some());

    running.stop_heartbeat().await;
    assert!(running.heartbeat.is_none());
    running.stop_heartbeat().await;
    assert!(running.heartbeat.is_none());

    running.stop_refresh().await;
    assert_eq!(refresh_impl.stops.load(Ordering::SeqCst), 1);
    assert!(running.refresh.is_none());
    running.stop_refresh().await;
    assert_eq!(refresh_impl.stops.load(Ordering::SeqCst), 1);

    running.close().await;
    assert!(running.pool.is_none());
    assert!(running.startup.is_none());
    running.close().await;
    assert!(running.pool.is_none());
    let closed = handle.store.session().await;
    assert!(matches!(closed, Err(DbError::Pool { .. })));
    drop(handle);
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn shutdown_calls_the_stop_steps_once() {
    let refresh_impl = Arc::new(CountingRefresh::default());
    let cloned_refresh = Arc::clone(&refresh_impl);
    let refresh: Arc<dyn CredentialRefresh> = cloned_refresh;
    let mut tasks = JoinSet::new();
    tasks.spawn(async {});
    let running = Running {
        state: DatabaseState { configured: false },
        startup: Some(Startup {
            outcome: StartupOutcome::NoDatabase,
            tasks,
        }),
        heartbeat: None,
        refresh: Some(refresh),
        pool: None,
    };
    running.shutdown().await;
    assert_eq!(refresh_impl.starts.load(Ordering::SeqCst), 0);
    assert_eq!(refresh_impl.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn migrate_passwords_rewrites_plain_password() {
    let (fixture, opened) = open_fixture(None).await;
    let user = String::from("alice");
    let plain: Option<&str> = Some("hunter2");
    execute_sql(&opened.handle.store, INSERT_USER, &[&user, &plain]).await;
    let absent: Option<&str> = None;
    execute_sql(
        &opened.handle.store,
        INSERT_USER,
        &[&"no-password", &absent],
    )
    .await;
    let report = migrate_passwords(&opened.handle).await.unwrap();
    assert_eq!(report, "Migrated 1 plaintext passwords to scrypt");
    let stored: String = query_value(&opened.handle.store, SELECT_USER_PASSWORD, &user).await;
    assert!(stored.starts_with("scrypt:"));
    assert_ne!(stored, "hunter2");
    let second = migrate_passwords(&opened.handle).await.unwrap();
    assert_eq!(second, "No plaintext passwords found");
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn migrate_agent_grants_reports_rewritten_and_missed() {
    let (fixture, opened) = open_fixture(None).await;
    let first_id = String::from("p1");
    let second_id = String::from("p2");
    seed_permission(&opened.handle.store, &first_id, ALPHA_LEGACY).await;
    seed_permission(&opened.handle.store, &second_id, ALPHA_LEGACY).await;
    install_skip_update_trigger(&opened.handle.store).await;
    let registry = AgentRegistry::default();
    let entry: Json = serde_json::from_str(ALPHA_ENTRY).unwrap();
    let entries = vec![entry];
    registry.load_agents_from_config(Some(&entries)).unwrap();
    let migrated = migrate_agent_grants(&registry, &opened.handle)
        .await
        .unwrap();
    assert_eq!(
        migrated,
        AgentGrantMigration {
            rewritten: 1,
            missed: 1,
        }
    );
    let first_agents: Vec<String> =
        query_value(&opened.handle.store, SELECT_PERMISSION_AGENTS, &first_id).await;
    assert_eq!(first_agents, vec![ALPHA_STABLE.to_owned()]);
    let second_agents: Vec<String> =
        query_value(&opened.handle.store, SELECT_PERMISSION_AGENTS, &second_id).await;
    assert_eq!(second_agents, vec![ALPHA_LEGACY.to_owned()]);
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn migrations_are_skipped_without_both_keys() {
    let handle = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    let empty = load_config("", &[]);
    let skipped = run_migrations(&handle, &empty, None).await.unwrap();
    assert!(skipped.is_none());

    let previous_only = load_config("", &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "previous")]);
    let skipped_previous = run_migrations(&handle, &previous_only, None).await.unwrap();
    assert!(skipped_previous.is_none());

    let master_only = load_config("general_settings:\n  master_key: current\n", &[]);
    let skipped_master = run_migrations(&handle, &master_only, None).await.unwrap();
    assert!(skipped_master.is_none());
}

#[tokio::test]
async fn run_migrations_needs_a_session() {
    let handle = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    let config = load_config(
        "general_settings:\n  master_key: current\n",
        &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "previous")],
    );
    let failed = run_migrations(
        &handle,
        &config,
        config.general_settings.master_key.as_ref(),
    )
    .await
    .expect_err("no pool opens no session");
    assert!(matches!(failed, DatabaseStepError::Session(_)));
}

#[tokio::test]
async fn run_migrations_returns_the_runner_outcome() {
    let handle = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    let config = load_config(
        "general_settings:\n  master_key: current\n",
        &[
            ("LITELLM_MIGRATE_FROM_MASTER_KEY", "previous"),
            ("LITELLM_SALT_KEY", "salt"),
        ],
    );
    let outcome = run_migrations(
        &handle,
        &config,
        config.general_settings.master_key.as_ref(),
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome.map(reported),
        Some(MigrationOutcome::Nothing(
            NothingToMigrate::SaltKeyEncryptsStoredValues
        ))
    ));
}

#[tokio::test]
async fn identical_master_keys_skip_storage() {
    let handle = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    let same_key = load_config(
        "general_settings:\n  master_key: previous\n",
        &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "previous")],
    );
    let same_key_outcome = run_migrations(
        &handle,
        &same_key,
        same_key.general_settings.master_key.as_ref(),
    )
    .await
    .unwrap();
    assert!(matches!(
        same_key_outcome.map(reported),
        Some(MigrationOutcome::Nothing(
            NothingToMigrate::NothingLeftToMigrate
        ))
    ));
}

fn reported(outcome: RotationOutcome) -> MigrationOutcome {
    match outcome {
        RotationOutcome::Reported(value) => *value,
        RotationOutcome::TimedOut(error) => panic!("unexpected deadline: {error}"),
    }
}

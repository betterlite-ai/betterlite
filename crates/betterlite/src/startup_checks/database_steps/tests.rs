#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::database_reencryption::outcome::{MigrationOutcome, NothingToMigrate};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::database_startup::refresh::{CredentialRefresh, RefreshFuture};
use betterlite_server_ops::database_startup::serving::{Startup, StartupOutcome};
use betterlite_server_ops::database_startup::state::DatabaseState;
use betterlite_test_ports::refused_port::RefusedPort;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;
use tokio_postgres::{Config as PgConfig, NoTls};

use super::{
    DatabaseStepError, OpenDatabase, build_buffer_redis, migrate_agent_grants, migrate_passwords,
    open_database, run_migrations, select_usage_redis,
};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::AgentGrantMigration;

const ALPHA_ENTRY: &str = r#"{"agent_name":"alpha","agent_card_params":{"model":"gpt-4o"}}"#;
const ALPHA_STABLE: &str = "8ed3f6ad685b959ead7022518e1af76cd816f8e8ec7ccdda1ed4018e8f2223f8";
const ALPHA_LEGACY: &str = "00afdb1e315efd7d8d96382f3925c7d46dee40711cffe80449b0dcb21f731322";
const CONFIG_TABLE: &str = r#"CREATE TABLE "LiteLLM_Config" (
    param_name TEXT NOT NULL,
    param_value JSONB,
    CONSTRAINT "LiteLLM_Config_pkey" PRIMARY KEY (param_name)
);"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[derive(Default)]
struct CountingRefresh {
    starts: AtomicUsize,
    stops: AtomicUsize,
}

impl CredentialRefresh for CountingRefresh {
    fn start(&self) {
        self.starts.fetch_add(1, Ordering::SeqCst);
    }

    fn stop(&self) -> RefreshFuture<'_> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

struct ConfigDatabase {
    fixture: PostgresFixture,
    pool: Pool,
    handle: DatabaseHandle,
}

impl ConfigDatabase {
    async fn open(statements: Vec<String>) -> Self {
        let fixture = provision_fixture(statements).await;
        let pg_config: PgConfig = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(pg_config, NoTls))
            .max_size(2)
            .build()
            .unwrap();
        let handle = DatabaseHandle {
            store: Arc::new(PostgresStore {
                pool: Some(pool.clone()),
            }),
            availability: Arc::new(Availability::default()),
        };
        Self {
            fixture,
            pool,
            handle,
        }
    }

    async fn close(self) {
        let Self {
            fixture,
            pool,
            handle,
        } = self;
        drop(handle);
        pool.close();
        tokio::task::yield_now().await;
        fixture.close_async().await.unwrap();
    }
}

fn environment_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn load_config(source: &str, pairs: &[(&str, &str)]) -> Config {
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

async fn open_fixture(
    refresh: Option<Arc<dyn CredentialRefresh>>,
) -> (PostgresFixture, OpenDatabase) {
    let fixture = provision_fixture(Vec::new()).await;
    let environment = environment_map(&[("DATABASE_URL", fixture.options.url.expose_secret())]);
    let config = load_config("", &[]);
    let availability = Arc::new(Availability::default());
    let opened = open_database(&config, &environment, refresh, availability)
        .await
        .unwrap()
        .expect("the database opens");
    (fixture, opened)
}

async fn close_opened(opened: OpenDatabase, fixture: PostgresFixture) {
    let OpenDatabase { running, handle } = opened;
    running.shutdown().await;
    drop(handle);
    tokio::task::yield_now().await;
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

async fn insert_password_user(store: &PostgresStore, user_id: &str, password: &str) {
    let user = user_id.to_owned();
    let secret = password.to_owned();
    let session = store.session().await.unwrap();
    session
        .execute(
            r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "password") VALUES ($1, $2)"#,
            &[&user, &secret],
        )
        .await
        .unwrap();
}

async fn insert_passwordless_user(store: &PostgresStore, user_id: &str) {
    let user = user_id.to_owned();
    let session = store.session().await.unwrap();
    session
        .execute(
            r#"INSERT INTO "LiteLLM_UserTable" ("user_id") VALUES ($1)"#,
            &[&user],
        )
        .await
        .unwrap();
}

async fn stored_password(store: &PostgresStore, user_id: &str) -> String {
    let user = user_id.to_owned();
    let session = store.session().await.unwrap();
    let row = session
        .query_one(
            r#"SELECT "password" FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#,
            &[&user],
        )
        .await
        .unwrap();
    row.try_get(0).unwrap()
}

async fn seed_agent_permission(store: &PostgresStore, id: &str, agents: &[String]) {
    let permission_id = id.to_owned();
    let session = store.session().await.unwrap();
    session
        .execute(
            r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, agents) VALUES ($1, $2)"#,
            &[&permission_id, &agents],
        )
        .await
        .unwrap();
}

async fn install_skip_update_trigger(store: &PostgresStore) {
    let session = store.session().await.unwrap();
    session
        .batch_execute(
            r#"CREATE OR REPLACE FUNCTION skip_p2_update() RETURNS trigger AS $$
BEGIN
    IF OLD.object_permission_id = 'p2' THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql"#,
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

async fn permission_agents(store: &PostgresStore, id: &str) -> Vec<String> {
    let permission_id = id.to_owned();
    let session = store.session().await.unwrap();
    let row = session
        .query_one(
            r#"SELECT agents FROM "LiteLLM_ObjectPermissionTable" WHERE object_permission_id = $1"#,
            &[&permission_id],
        )
        .await
        .unwrap();
    row.try_get(0).unwrap()
}

async fn usage_redis_without_environment(
    database: Option<&DatabaseHandle>,
    config: &Config,
    factory: &Arc<LiveClientFactory>,
) -> Option<Arc<RedisCache>> {
    let environment = BTreeMap::new();
    select_usage_redis(database, config, &environment, Arc::clone(factory))
        .await
        .unwrap()
}

async fn buffer_without_environment(
    config: &Config,
    usage: Option<&Arc<RedisCache>>,
    factory: &Arc<LiveClientFactory>,
) -> Option<Arc<RedisCache>> {
    let environment = BTreeMap::new();
    build_buffer_redis(config, usage, &environment, Arc::clone(factory))
        .await
        .unwrap()
}

async fn assert_persisted_redis_none(
    general_settings: &str,
    config: &Config,
    factory: &Arc<LiveClientFactory>,
) {
    let database = config_database(general_settings).await;
    let selected = usage_redis_without_environment(Some(&database.handle), config, factory).await;
    assert!(selected.is_none());
    database.close().await;
}

#[tokio::test]
async fn open_database_returns_none_without_database_url() {
    let config = load_config("", &[]);
    let availability = Arc::new(Availability::default());
    let empty = BTreeMap::new();
    let opened = open_database(&config, &empty, None, Arc::clone(&availability))
        .await
        .unwrap();
    assert!(opened.is_none());

    let direct = environment_map(&[("DIRECT_URL", "postgres://direct-host/direct-db")]);
    let direct_opened = open_database(&config, &direct, None, Arc::clone(&availability))
        .await
        .unwrap();
    assert!(direct_opened.is_none());

    let blank = environment_map(&[
        ("DATABASE_URL", ""),
        ("DIRECT_URL", "postgres://direct-host/direct-db"),
    ]);
    let blank_opened = open_database(&config, &blank, None, Arc::clone(&availability))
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
    let opened = open_database(&config, &environment, None, Arc::clone(&availability))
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
    let refresh: Arc<dyn CredentialRefresh> = Arc::clone(&refresh_impl);
    let (fixture, opened) = open_fixture(Some(refresh)).await;
    let OpenDatabase {
        mut running,
        handle,
    } = opened;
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
    tokio::task::yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn shutdown_calls_the_stop_steps_once() {
    let refresh_impl = Arc::new(CountingRefresh::default());
    let refresh: Arc<dyn CredentialRefresh> = Arc::clone(&refresh_impl);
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
    insert_password_user(&opened.handle.store, &user, "hunter2").await;
    insert_passwordless_user(&opened.handle.store, "no-password").await;
    let report = migrate_passwords(&opened.handle).await.unwrap();
    assert_eq!(report, "Migrated 1 plaintext passwords to scrypt");
    let stored = stored_password(&opened.handle.store, &user).await;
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
    let legacy_agents = vec![ALPHA_LEGACY.to_owned()];
    seed_agent_permission(&opened.handle.store, &first_id, &legacy_agents).await;
    seed_agent_permission(&opened.handle.store, &second_id, &legacy_agents).await;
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
    let first_agents = permission_agents(&opened.handle.store, &first_id).await;
    assert_eq!(first_agents, vec![ALPHA_STABLE.to_owned()]);
    let second_agents = permission_agents(&opened.handle.store, &second_id).await;
    assert_eq!(second_agents, vec![ALPHA_LEGACY.to_owned()]);
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn migrations_are_skipped_without_both_keys() {
    let handle = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
    };
    let empty = load_config("", &[]);
    let skipped = run_migrations(&handle, &empty).await.unwrap();
    assert!(skipped.is_none());

    let previous_only = load_config("", &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "previous")]);
    let skipped_previous = run_migrations(&handle, &previous_only).await.unwrap();
    assert!(skipped_previous.is_none());

    let master_only = load_config("general_settings:\n  master_key: current\n", &[]);
    let skipped_master = run_migrations(&handle, &master_only).await.unwrap();
    assert!(skipped_master.is_none());
}

#[tokio::test]
async fn run_migrations_needs_a_session() {
    let handle = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
    };
    let config = load_config(
        "general_settings:\n  master_key: current\n",
        &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "previous")],
    );
    let failed = run_migrations(&handle, &config)
        .await
        .expect_err("no pool opens no session");
    assert!(matches!(failed, DatabaseStepError::Session { .. }));
}

#[tokio::test]
async fn run_migrations_returns_the_runner_outcome() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let config = load_config(
        "general_settings:\n  master_key: current\n",
        &[
            ("LITELLM_MIGRATE_FROM_MASTER_KEY", "previous"),
            ("LITELLM_SALT_KEY", "salt"),
        ],
    );
    let outcome = run_migrations(&database.handle, &config).await.unwrap();
    assert!(matches!(
        outcome,
        Some(MigrationOutcome::Nothing(
            NothingToMigrate::SaltKeyEncryptsStoredValues
        ))
    ));
    let same_key = load_config(
        "general_settings:\n  master_key: previous\n",
        &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "previous")],
    );
    let same_key_outcome = run_migrations(&database.handle, &same_key).await.unwrap();
    assert!(matches!(
        same_key_outcome,
        Some(MigrationOutcome::Nothing(
            NothingToMigrate::NothingLeftToMigrate
        ))
    ));
    database.close().await;
}

#[tokio::test]
async fn redis_functions_return_none_without_configuration() {
    let factory = Arc::new(LiveClientFactory::new(None));
    let empty_config = load_config(
        "general_settings:\n  use_redis_transaction_buffer: false\n",
        &[],
    );
    assert!(
        usage_redis_without_environment(None, &empty_config, &factory)
            .await
            .is_none()
    );
    assert!(
        buffer_without_environment(&empty_config, None, &factory)
            .await
            .is_none()
    );
    let default_config = load_config("", &[]);
    assert!(
        buffer_without_environment(&default_config, None, &factory)
            .await
            .is_none()
    );
    assert_persisted_redis_none(r#"{"master_key": "sk-x"}"#, &default_config, &factory).await;
    assert_persisted_redis_none(r#"{"coordination_redis": {}}"#, &default_config, &factory).await;
    let rowless = ConfigDatabase::open(vec![CONFIG_TABLE.to_owned()]).await;
    assert!(
        usage_redis_without_environment(Some(&rowless.handle), &default_config, &factory)
            .await
            .is_none()
    );
    rowless.close().await;
}

#[tokio::test]
async fn select_usage_redis_ignores_an_unreadable_row() {
    let database = config_database(r#"["coordination_redis"]"#).await;
    let config = load_config("", &[]);
    let environment = BTreeMap::new();
    let factory = Arc::new(LiveClientFactory::new(None));
    let ignored = select_usage_redis(
        Some(&database.handle),
        &config,
        &environment,
        Arc::clone(&factory),
    )
    .await
    .unwrap();
    assert!(ignored.is_none());
    database.close().await;
}

#[tokio::test]
async fn select_usage_redis_uses_the_given_factory() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let statements = vec![
        CONFIG_TABLE.to_owned(),
        format!(
            r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES ('general_settings', jsonb_build_object('coordination_redis', jsonb_build_object('host', '127.0.0.1', 'port', {port}, 'socket_timeout', 1.0, 'socket_connect_timeout', 1.0)))"#
        ),
    ];
    let database = ConfigDatabase::open(statements).await;
    let config = load_config("", &[]);
    let environment = BTreeMap::new();
    let factory = Arc::new(LiveClientFactory::new(None));
    let selected = select_usage_redis(
        Some(&database.handle),
        &config,
        &environment,
        Arc::clone(&factory),
    )
    .await
    .unwrap()
    .expect("the persisted coordination Redis is built");
    assert!(Arc::ptr_eq(&selected.transport.factory, &factory));
    assert_eq!(
        selected.transport.settings.host.as_deref(),
        Some("127.0.0.1")
    );
    assert_eq!(selected.transport.settings.port, Some(i64::from(port)));
    assert_eq!(selected.default_ttl, 60);
    database.close().await;
}

#[tokio::test]
async fn build_buffer_redis_uses_the_given_factory() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let port_text = port.to_string();
    let config = load_config(
        "general_settings:\n  use_redis_transaction_buffer: true\n",
        &[],
    );
    let environment = environment_map(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", port_text.as_str()),
        ("REDIS_SOCKET_TIMEOUT", "1.0"),
    ]);
    let factory = Arc::new(LiveClientFactory::new(None));
    let built = build_buffer_redis(&config, None, &environment, Arc::clone(&factory))
        .await
        .unwrap()
        .expect("the transaction buffer Redis is built");
    assert!(Arc::ptr_eq(&built.transport.factory, &factory));
    assert_eq!(built.transport.settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(built.transport.settings.port, Some(i64::from(port)));

    let usage_config = load_config("", &[]);
    let empty_environment = BTreeMap::new();
    let reused = build_buffer_redis(
        &usage_config,
        Some(&built),
        &empty_environment,
        Arc::clone(&factory),
    )
    .await
    .unwrap()
    .expect("the usage Redis is reused as the buffer");
    assert!(Arc::ptr_eq(&reused, &built));
}

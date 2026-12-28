use super::super::lifecycle::ProbeGeneration as _;
use crate::background_jobs::heartbeat::PostgresHeartbeat;
use crate::background_jobs::ports::WorkerHeartbeat as _;
use betterlite_db::database_refresh::access::{RefreshFuture, RefreshTrigger};
use betterlite_db::database_refresh::endpoint::DatabaseUrlSlot;
use betterlite_db::database_refresh::generation::{GenerationOptions, PoolGeneration};
use betterlite_db::database_refresh::replacement::recreate;
use betterlite_db::db_lifecycle::health::HealthFailure;
use betterlite_db::db_lifecycle::{HealthFailureReporter, LifecycleFuture};
use betterlite_db::worker_heartbeat::{HeartbeatDatabase as _, SystemWorkerIdentity};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::SyncSecretReader;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use futures_util::FutureExt as _;
use futures_util::future::{Either, select};
use std::convert::Infallible;
use std::mem;
use std::ptr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::task::yield_now;
use tokio::time::{sleep, timeout};

use super::ConfigDatabase;
use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::auth_reconnect::settings::ReconnectSettings;
use betterlite_db::database_refresh::handle::{PoolHandle as _, PoolProvider as _};
use betterlite_db::database_refresh::native::{NativePool, NativePoolProvider};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::DatabaseFailure as _;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::database_startup::reader::NativePools;
use betterlite_server_ops::database_startup::refresh::CredentialRefresh;
use betterlite_server_ops::database_startup::serving::{Startup, StartupOutcome};
use betterlite_server_ops::database_startup::state::DatabaseState;
use betterlite_test_ports::refused_port::RefusedPort;
use deadpool_postgres::Client;
use secrecy::{ExposeSecret, SecretString};
use std::future::pending;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;

use super::super::open::finish;
use super::super::settings::StartupMasterKey;
use super::super::{DatabasePrepareError, DatabaseStepError, OpenDatabase, open_database};
use super::super::{lifecycle, settings};
use super::provision_fixture;
use super::support::capture_logs;
use super::{CountingRefresh, close_opened, environment_map, load_config, open_with_replica};
use super::{lifecycle_inputs, serving_reconnect, stalled_handle, stalled_pool, unreachable_pool};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::proxy_state::ProxyStateVariable;
use betterlite_db::database_tokens::strategy::DatabaseTokenError;
use betterlite_server_ops::database_startup::tokens::ProductionTokenError;

const REQUEST_TOLERATED: &str = "general_settings:\n  allow_requests_on_db_unavailable: true\n";
const PRE_CONNECT_WARNING: &str = "database connection failed before setup; continuing without a database because allow_requests_on_db_unavailable is enabled";
const POST_CONNECT_WARNING: &str = "Retaining the connected Prisma client after a post-connect startup step failed: the database lifecycle operation failed. The DB health watchdog keeps probing and reconnects once the database recovers.";

fn unavailable_handle() -> DatabaseHandle {
    DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    }
}

fn finish_config(tolerated: bool) -> Config {
    let source = if tolerated { REQUEST_TOLERATED } else { "" };
    load_config(source, &[])
}

fn counting_refresh() -> (Arc<CountingRefresh>, Arc<dyn CredentialRefresh>) {
    let refresh = Arc::new(CountingRefresh::default());
    let trait_refresh: Arc<dyn CredentialRefresh> = Arc::<CountingRefresh>::clone(&refresh);
    (refresh, trait_refresh)
}

fn closed_pool_running(
    port: u16,
    refresh: Arc<dyn CredentialRefresh>,
) -> (Running, DatabaseHandle) {
    let url = SecretString::from(format!(
        "postgres://postgres:postgres@127.0.0.1:{port}/postgres?sslmode=disable"
    ));
    let pool = Arc::new(NativePoolProvider.build(&url, None).unwrap());
    let handle = DatabaseHandle {
        store: Arc::new(pool.store()),
        reader: Arc::new(pool.store()),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    pool.close();
    let running = Running {
        state: DatabaseState { configured: true },
        startup: Some(Startup {
            outcome: StartupOutcome::NoDatabase,
            tasks: JoinSet::new(),
        }),
        refresh: Some(refresh),
        pool: Some(NativePools {
            writer: pool,
            reader: None,
        }),
    };
    (running, handle)
}

fn writer_only(pool: &Arc<NativePool>, handle: &DatabaseHandle) -> Arc<ServingReconnect> {
    let settings = ReconnectSettings::default();
    serving_reconnect(
        pool,
        &handle.availability,
        settings,
        Arc::new(SystemClock),
        None,
    )
}

fn database_url(port: u16) -> String {
    format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres?sslmode=disable")
}

#[tokio::test]
async fn open_database_tolerates_a_preconnect_connection_failure() {
    let refused = RefusedPort::bind().unwrap();
    let url = database_url(refused.address.port());
    let environment = environment_map(&[("DATABASE_URL", url.as_str())]);
    let config = load_config(REQUEST_TOLERATED, &[("DISABLE_SCHEMA_UPDATE", "true")]);
    let (logs, _guard) = capture_logs();
    let opened = open_database(
        &config,
        &environment,
        None,
        Arc::new(Availability::default()),
        lifecycle_inputs(),
    )
    .await
    .expect("a connection failure is tolerated");
    assert!(opened.is_none());
    assert!(logs.contents().contains(PRE_CONNECT_WARNING));
}

#[tokio::test]
async fn open_database_fails_preconnect_without_the_outage_policy() {
    let refused = RefusedPort::bind().unwrap();
    let url = database_url(refused.address.port());
    let environment = environment_map(&[("DATABASE_URL", url.as_str())]);
    let config = load_config("", &[("DISABLE_SCHEMA_UPDATE", "true")]);
    let (logs, _guard) = capture_logs();
    let error = open_database(
        &config,
        &environment,
        None,
        Arc::new(Availability::default()),
        lifecycle_inputs(),
    )
    .await
    .err()
    .expect("the connection failure stops startup");
    let DatabaseStepError::Start(source) = error else {
        panic!("expected a startup failure");
    };
    assert!(source.is_connection_failure());
    assert!(!logs.contents().contains(PRE_CONNECT_WARNING));
}

#[tokio::test]
async fn open_database_rejects_a_permanent_preconnect_failure_when_tolerated() {
    let refused = RefusedPort::bind().unwrap();
    let url = database_url(refused.address.port());
    let environment = environment_map(&[("DATABASE_URL", url.as_str())]);
    let config = load_config(REQUEST_TOLERATED, &[("USE_PRISMA_DB_PUSH", "true")]);
    let (logs, _guard) = capture_logs();
    let error = open_database(
        &config,
        &environment,
        None,
        Arc::new(Availability::default()),
        lifecycle_inputs(),
    )
    .await
    .err()
    .expect("a setup failure stops startup even when outages are tolerated");
    let DatabaseStepError::Start(source) = error else {
        panic!("expected a startup failure");
    };
    assert!(!source.is_connection_failure());
    assert!(!logs.contents().contains(PRE_CONNECT_WARNING));
}

#[tokio::test]
async fn opened_database_starts_views_and_configured_watchdog() {
    let fixture = provision_fixture(Vec::new()).await;
    let environment = environment_map(&[("DATABASE_URL", fixture.options.url.expose_secret())]);
    let config = load_config("", &[("PRISMA_HEALTH_WATCHDOG_INTERVAL_SECONDS", "45")]);
    let (logs, _guard) = capture_logs();
    let opened = open_database(
        &config,
        &environment,
        None,
        Arc::new(Availability::default()),
        lifecycle_inputs(),
    )
    .await
    .unwrap()
    .expect("the database opens");
    assert!(
        logs.contents()
            .contains("Started Prisma DB health watchdog (interval=45s")
    );
    close_opened(opened, fixture).await;
    let stopped = logs.contents();
    assert!(stopped.contains("Stopped Prisma DB health watchdog"));
    assert!(stopped.contains("Stopped the Prisma spend view setup task"));
}

#[tokio::test(start_paused = true)]
async fn lifecycle_startup_probe_is_skipped_only_when_disabled() {
    let config = load_config("", &[]);
    let handle = unavailable_handle();
    let mut disabled = lifecycle_inputs();
    disabled.health_check_disabled = vault_disables_probe(&config);
    let pool = unreachable_pool();
    let (disabled_lifecycle, skipped) = lifecycle::start(
        &config,
        disabled,
        &handle,
        None,
        writer_only(&pool, &handle),
    )
    .await;
    assert!(skipped.is_none());
    disabled_lifecycle.stop().await;

    let enabled = lifecycle_inputs();
    let (enabled_lifecycle, failure) =
        lifecycle::start(&config, enabled, &handle, None, writer_only(&pool, &handle)).await;
    let reported = failure.expect("the startup probe reports the unavailable database");
    assert!(reported.is_connection_failure());
    assert_eq!(
        reported.to_string(),
        "the database lifecycle operation failed"
    );
    enabled_lifecycle.stop().await;
}

fn vault_disables_probe(config: &Config) -> bool {
    let lookup = SecretLookup::environment_only();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(ManagerState {
        client: SecretManagerClient::Vault(Arc::new(DisableProbe)),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }));
    settings::startup_secrets(
        config,
        &environment_map(&[]),
        &lookup,
        StartupMasterKey::Resolve,
    )
    .unwrap()
    .health_check_disabled
}

#[tokio::test(start_paused = true)]
async fn finish_retains_the_database_on_a_tolerated_connection_failure() {
    let refused = RefusedPort::bind().unwrap();
    let (refresh, trait_refresh) = counting_refresh();
    let (running, handle) = closed_pool_running(refused.address.port(), trait_refresh);
    let store = Arc::clone(&handle.store);
    let config = finish_config(true);
    let (logs, _guard) = capture_logs();
    let opened = finish(&config, lifecycle_inputs(), running, handle, None)
        .await
        .expect("the connected database is retained");
    assert!(logs.contents().contains(POST_CONNECT_WARNING));
    assert_eq!(refresh.stops.load(Ordering::SeqCst), 0);
    assert!(opened.running.pool.is_some());
    assert!(opened.running.startup.is_some());
    assert!(opened.running.refresh.is_some());
    assert!(Arc::ptr_eq(&opened.handle.store, &store));
    opened.lifecycle.stop().await;
    opened.running.shutdown().await;
    drop(opened.handle);
    assert_eq!(refresh.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn open_puts_the_serving_reconnect_on_the_handle() {
    let refused = RefusedPort::bind().unwrap();
    let (_refresh, trait_refresh) = counting_refresh();
    let (running, handle) = closed_pool_running(refused.address.port(), trait_refresh);
    assert!(handle.reconnect.is_none());
    let config = finish_config(true);
    let url = SecretString::from("postgres://startup.example/proxy");
    let opened = finish(&config, lifecycle_inputs(), running, handle, Some(url))
        .await
        .expect("the connected database is retained");
    let reconnect = opened
        .handle
        .reconnect
        .as_ref()
        .expect("finish puts the serving reconnect on the handle");
    let engine = reconnect.policy.engine();
    let writer = &opened.running.pool.as_ref().unwrap().writer;
    assert!(Arc::ptr_eq(&engine.pool, writer));
    assert!(Arc::ptr_eq(
        &engine.availability,
        &opened.handle.availability
    ));
    assert!(engine.reader.is_none());
    assert_eq!(reconnect.settings, config.sections.auth_reconnect);
    let kept = reconnect.url.as_ref().map(ExposeSecret::expose_secret);
    assert_eq!(kept, Some("postgres://startup.example/proxy"));
    opened.lifecycle.stop().await;
    opened.running.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn finish_stops_tasks_and_errors_on_a_fatal_post_connect_failure() {
    let refused = RefusedPort::bind().unwrap();
    let (refresh, trait_refresh) = counting_refresh();
    let (running, handle) = closed_pool_running(refused.address.port(), trait_refresh);
    let config = finish_config(false);
    let (logs, _guard) = capture_logs();
    let error = finish(&config, lifecycle_inputs(), running, handle, None)
        .await
        .err()
        .expect("a fatal failure stops startup");
    assert_eq!(refresh.stops.load(Ordering::SeqCst), 1);
    let text = logs.contents();
    assert!(text.contains("Stopped Prisma DB health watchdog"));
    assert!(text.contains("Stopped the Prisma spend view setup task"));
    assert!(!text.contains("Retaining the connected Prisma client"));
    let DatabaseStepError::Lifecycle(source) = error else {
        panic!("expected a lifecycle failure");
    };
    assert!(source.is_connection_failure());
}

#[tokio::test]
async fn unavailable_direct_url_stops_required_deployment() {
    let fixture = provision_fixture(Vec::new()).await;
    let refused = RefusedPort::bind().unwrap();
    let direct = database_url(refused.address.port());
    let environment = environment_map(&[
        ("DATABASE_URL", fixture.options.url.expose_secret()),
        ("DIRECT_URL", direct.as_str()),
    ]);
    let config = load_config(REQUEST_TOLERATED, &[]);
    let error = open_database(
        &config,
        &environment,
        None,
        Arc::new(Availability::default()),
        lifecycle_inputs(),
    )
    .await
    .err()
    .expect("deployment must fail");
    let DatabaseStepError::Start(source) = error else {
        panic!("expected a startup failure");
    };
    assert!(!source.is_connection_failure());
    fixture.close_async().await.unwrap();
}

struct DisableProbe;

impl SyncSecretReader for DisableProbe {
    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        if secret_name == "LITELLM_MASTER_KEY" {
            return None;
        }
        assert_eq!(secret_name, "DISABLE_PRISMA_HEALTH_CHECK_ON_STARTUP");
        Some(SecretString::from("true"))
    }
}

#[derive(Default)]
pub(super) struct Reporter(Mutex<Vec<HealthFailure>>);

impl HealthFailureReporter for Reporter {
    fn report(&self, failure: HealthFailure) -> LifecycleFuture<'_, ()> {
        Box::pin(async move {
            self.0.lock().unwrap().push(failure);
        })
    }
}

#[tokio::test(start_paused = true)]
async fn readiness_reports_failures_with_their_probe_duration() {
    let reporter = Arc::new(Reporter::default());
    let mut inputs = lifecycle_inputs();
    inputs.reporter = Arc::<Reporter>::clone(&reporter);
    let handle = stalled_handle();
    let pool = stalled_pool();
    let config = load_config("", &[]);
    let (active, failure) =
        lifecycle::start(&config, inputs, &handle, None, writer_only(&pool, &handle)).await;
    assert!(matches!(
        failure,
        Some(lifecycle::LifecycleDatabaseError::Timeout)
    ));
    active.stop().await;
    let events = mem::take(&mut *reporter.0.lock().unwrap());
    assert_eq!(events.len(), 2);
    let expected = Duration::from_secs(5)..Duration::from_millis(5_010);
    assert!(events.iter().all(|event| event.message
        == "the database lifecycle operation timed out"
        && expected.contains(&event.duration)));
}

#[tokio::test(start_paused = true)]
async fn cancelling_startup_drops_the_watchdog_and_views() {
    let config = load_config("", &[]);
    let handle = unavailable_handle();
    let pool = unreachable_pool();
    let start = lifecycle::start(
        &config,
        lifecycle_inputs(),
        &handle,
        None,
        writer_only(&pool, &handle),
    );
    let Err(_elapsed) = timeout(Duration::from_millis(100), start).await else {
        panic!("the readiness retry should still be pending");
    };
    yield_now().await;
    assert_eq!(Arc::strong_count(&handle.store), 1);
}

struct NoRefresh;

impl RefreshTrigger for NoRefresh {
    type Error = Infallible;

    fn token_expired(&self) -> bool {
        false
    }

    fn refresh(&self) -> RefreshFuture<'_, Infallible> {
        Box::pin(async { Ok(()) })
    }

    fn minted_url(&self) -> Result<Option<SecretString>, Infallible> {
        Ok(None)
    }
}

#[tokio::test]
async fn planned_replacement_suppresses_only_the_recovered_probe() {
    let fixture = provision_fixture(Vec::new()).await;
    let initial_pool = NativePoolProvider
        .build(&fixture.options.url, None)
        .unwrap();
    let pool = Arc::new(initial_pool);
    pool.close();
    let generation = pool_generation(Arc::clone(&pool));
    let reporter = Arc::new(Reporter::default());
    let mut inputs = lifecycle_inputs();
    inputs.reporter = Arc::<Reporter>::clone(&reporter);
    let factory_generation = Arc::clone(&generation);
    inputs.writer_generation = Some(Box::new(move |_initial| factory_generation));
    let handle = DatabaseHandle {
        availability: Arc::new(Availability::default()),
        store: Arc::new(pool.store()),
        reader: Arc::new(pool.store()),
        reconnect: None,
    };
    let config = load_config("", &[]);
    let mut starting = Box::pin(lifecycle::start(
        &config,
        inputs,
        &handle,
        None,
        writer_only(&pool, &handle),
    ));
    // The failed first probe has queued a report but has not yet yielded to it.
    assert!(starting.as_mut().now_or_never().is_none());
    assert!(
        recreate(&generation, &fixture.options.url, None, Some(0))
            .await
            .unwrap()
    );
    let (active, failure) = starting.await;
    assert!(failure.is_none());
    active.stop().await;
    assert!(reporter.0.lock().unwrap().is_empty());
    generation.observe().handle.unwrap().close();
    generation.shutdown().await;
    fixture.close_async().await.unwrap();
}

fn pool_generation(initial: Arc<NativePool>) -> Arc<PoolGeneration<NativePoolProvider, NoRefresh>> {
    let options = GenerationOptions {
        recreate_uses_datasource: true,
        iam_token_db_auth: false,
        token_auth: None,
        db_url_env_var: "DATABASE_URL".to_owned(),
        url: DatabaseUrlSlot::default(),
        iam_endpoint: None,
        log_prefix: String::new(),
    };
    Arc::new(
        PoolGeneration::<NativePoolProvider, NoRefresh>::new(
            Arc::new(NativePoolProvider),
            options,
            Some(initial),
            None,
            None,
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn writer_generation_starts_with_the_opened_pool() {
    let fixture = provision_fixture(Vec::new()).await;
    let environment = environment_map(&[("DATABASE_URL", fixture.options.url.expose_secret())]);
    let mut inputs = lifecycle_inputs();
    let bound = Arc::new(Mutex::new(None));
    let initial = Arc::clone(&bound);
    inputs.writer_generation = Some(Box::new(move |pool| {
        *initial.lock().unwrap() = Some(Arc::clone(&pool));
        pool_generation(pool)
    }));
    let opened = open_database(
        &load_config("", &[]),
        &environment,
        None,
        Arc::new(Availability::default()),
        inputs,
    )
    .await
    .unwrap()
    .unwrap();
    let observed = bound.lock().unwrap().take().unwrap();
    assert!(Arc::ptr_eq(
        &observed,
        &opened.running.pool.as_ref().unwrap().writer
    ));
    let session = opened.handle.store.session().await.unwrap();
    drop(session);
    observed.close();
    assert!(opened.handle.store.pool.as_ref().unwrap().is_closed());
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn startup_retains_the_reader_when_the_writer_is_refused() {
    let reader = ConfigDatabase::open(Vec::new()).await;
    let refused = RefusedPort::bind().unwrap();
    let url = database_url(refused.address.port());
    let environment = environment_map(&[("DATABASE_URL", url.as_str())]);
    let mut inputs = lifecycle_inputs();
    inputs.reader = Some(Arc::clone(&reader.handle.store));
    let config = load_config("", &[("DISABLE_SCHEMA_UPDATE", "true")]);
    let availability = Arc::new(Availability::default());
    availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let opened = open_database(
        &config,
        &environment,
        None,
        Arc::clone(&availability),
        inputs,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(availability.writer_unavailable.load(Ordering::SeqCst));
    assert!(!availability.reader_unavailable.load(Ordering::SeqCst));
    assert!(opened.handle.store.pool.is_some());
    opened.lifecycle.stop().await;
    opened.running.shutdown().await;
    reader.close().await;
}

#[tokio::test]
async fn startup_retains_the_writer_when_the_reader_is_unavailable() {
    let fixture = provision_fixture(Vec::new()).await;
    let environment = environment_map(&[("DATABASE_URL", fixture.options.url.expose_secret())]);
    let mut inputs = lifecycle_inputs();
    inputs.reader = Some(unavailable_handle().store);
    let (logs, _guard) = capture_logs();
    let availability = Arc::new(Availability::default());
    availability
        .writer_unavailable
        .store(true, Ordering::SeqCst);
    let opened = open_database(
        &load_config("", &[]),
        &environment,
        None,
        Arc::clone(&availability),
        inputs,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!availability.writer_unavailable.load(Ordering::SeqCst));
    assert!(availability.reader_unavailable.load(Ordering::SeqCst));
    assert!(
        logs.contents()
            .contains("Falling back to the writer for reads")
    );
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn view_setup_publishes_the_spend_logs_estimate_through_lifecycle_state() {
    let fixture = provision_fixture(vec![
        String::from(r#"CREATE TABLE "LiteLLM_SpendLogs" (id BIGINT)"#),
        String::from(r#"INSERT INTO "LiteLLM_SpendLogs" VALUES (1), (2), (3), (4), (5)"#),
        String::from(r#"ANALYZE "LiteLLM_SpendLogs""#),
    ])
    .await;
    let environment = environment_map(&[("DATABASE_URL", fixture.options.url.expose_secret())]);
    let config = load_config(
        "general_settings:\n  disable_prisma_schema_update: true\n",
        &[],
    );
    let opened = open_database(
        &config,
        &environment,
        None,
        Arc::new(Availability::default()),
        lifecycle_inputs(),
    )
    .await
    .unwrap()
    .unwrap();
    let state = Arc::clone(&opened.state);
    timeout(Duration::from_secs(10), async {
        while state.get_proxy_state_variable(ProxyStateVariable::SpendLogsRowCount) != 5 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        state.get_proxy_state_variable(ProxyStateVariable::SpendLogsRowCount),
        5
    );
    close_opened(opened, fixture).await;
}

struct PendingReporter(Arc<Notify>);

impl HealthFailureReporter for PendingReporter {
    fn report(&self, failure: HealthFailure) -> LifecycleFuture<'_, ()> {
        Box::pin(async move {
            assert!(!failure.message.is_empty());
            self.0.notify_one();
            pending::<()>().await;
        })
    }
}

#[tokio::test(start_paused = true)]
async fn dropping_startup_cancels_pending_reports() {
    let entered = Arc::new(Notify::new());
    let mut inputs = lifecycle_inputs();
    inputs.reporter = Arc::new(PendingReporter(Arc::clone(&entered)));
    let config = load_config("", &[]);
    let handle = unavailable_handle();
    let pool = unreachable_pool();
    let mut start = Box::pin(lifecycle::start(
        &config,
        inputs,
        &handle,
        None,
        writer_only(&pool, &handle),
    ));
    match select(Box::pin(entered.notified()), &mut start).await {
        Either::Left(_) => {}
        Either::Right(_) => panic!("readiness finished before the first report"),
    }
    drop(start);
    yield_now().await;
    assert_eq!(Arc::strong_count(&handle.store), 1);
    assert_eq!(Arc::strong_count(&entered), 1);
}

#[tokio::test(start_paused = true)]
async fn stop_drains_pending_reports_without_waiting_for_the_callback() {
    let entered = Arc::new(Notify::new());
    let mut inputs = lifecycle_inputs();
    inputs.reporter = Arc::new(PendingReporter(Arc::clone(&entered)));
    let config = load_config("", &[]);
    let handle = unavailable_handle();
    let pool = unreachable_pool();
    let (active, failure) =
        lifecycle::start(&config, inputs, &handle, None, writer_only(&pool, &handle)).await;
    assert!(failure.is_some());
    entered.notified().await;
    timeout(Duration::from_millis(100), active.stop())
        .await
        .unwrap();
    drop(active);
    assert_eq!(Arc::strong_count(&entered), 1);
    assert_eq!(Arc::strong_count(&handle.store), 1);
}

#[tokio::test]
async fn rejected_writer_login_keeps_a_healthy_reader_but_fails_with_two_bad_connections() {
    let reader = ConfigDatabase::open(Vec::new()).await;
    let raw = reader.fixture.options.url.expose_secret();
    let (scheme, address) = raw.split_once("://").unwrap();
    let host = address
        .rsplit_once('@')
        .map_or(address, |(_, endpoint)| endpoint);
    let url = format!("{scheme}://b10292_missing_role:invalid@{host}");
    let env = environment_map(&[("DATABASE_URL", &url)]);
    let config = load_config("", &[("DISABLE_SCHEMA_UPDATE", "true")]);
    let flags = Arc::new(Availability::default());
    let mut inputs = lifecycle_inputs();
    inputs.reader = Some(Arc::clone(&reader.handle.store));
    let opened = open_database(&config, &env, None, Arc::clone(&flags), inputs)
        .await
        .unwrap()
        .unwrap();
    assert!(flags.writer_unavailable.load(Ordering::SeqCst));
    opened.lifecycle.stop().await;
    opened.running.shutdown().await;
    let mut missing = lifecycle_inputs();
    missing.reader = Some(unavailable_handle().store);
    let (logs, _guard) = capture_logs();
    let error = open_database(&config, &env, None, flags, missing)
        .await
        .err()
        .unwrap();
    let DatabaseStepError::Start(source) = error else {
        panic!("expected a writer login failure");
    };
    assert!(!source.is_connection_failure());
    let text = logs.contents();
    assert!(!text.contains("Failed to connect to read replica DB"));
    assert!(!text.contains("Falling back to the writer for reads"));
    reader.close().await;
}

#[tokio::test]
async fn stalled_writer_handshake_falls_back_to_reader() {
    let reader = ConfigDatabase::open(Vec::new()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = database_url(listener.local_addr().unwrap().port());
    let env = environment_map(&[("DATABASE_URL", &url)]);
    let config = load_config("", &[("DISABLE_SCHEMA_UPDATE", "true")]);
    let flags = Arc::new(Availability::default());
    let mut inputs = lifecycle_inputs();
    inputs.reader = Some(Arc::clone(&reader.handle.store));
    let start = open_database(&config, &env, None, Arc::clone(&flags), inputs);
    let pending_connection = select(Box::pin(start), Box::pin(listener.accept()));
    let Either::Right((connection, starting)) = timeout(Duration::from_secs(5), pending_connection)
        .await
        .unwrap()
    else {
        panic!("startup finished before PostgreSQL accepted the writer connection");
    };
    let (stalled, _peer) = connection.unwrap();
    let opened = timeout(Duration::from_secs(15), starting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(flags.writer_unavailable.load(Ordering::SeqCst));
    assert!(!flags.reader_unavailable.load(Ordering::SeqCst));
    drop(stalled);
    opened.lifecycle.stop().await;
    opened.running.shutdown().await;
    reader.close().await;
}

const HEARTBEAT_ROWS: &str = r#"SELECT COUNT(*) FROM "LiteLLM_ProxyWorkerHeartbeat""#;

async fn heartbeat_rows(control: &Client) -> i64 {
    let row = control.query_one(HEARTBEAT_ROWS, &[]).await.unwrap();
    row.get::<_, i64>(0)
}

async fn open_while_writer_refuses(
    writer: &ConfigDatabase,
    reader: &ConfigDatabase,
    flags: &Arc<Availability>,
) -> OpenDatabase {
    let admin = reader.handle.store.session().await.unwrap();
    let name = writer.fixture.options.config.get_dbname().unwrap();
    let alter = format!(r#"ALTER DATABASE "{name}" ALLOW_CONNECTIONS"#);
    admin
        .batch_execute(&format!("{alter} false"))
        .await
        .unwrap();
    let env = environment_map(&[("DATABASE_URL", writer.fixture.options.url.expose_secret())]);
    let mut inputs = lifecycle_inputs();
    inputs.reader = Some(Arc::clone(&reader.handle.store));
    let config = load_config("", &[("DISABLE_SCHEMA_UPDATE", "true")]);
    let start = open_database(&config, &env, None, Arc::clone(flags), inputs).await;
    admin.batch_execute(&format!("{alter} true")).await.unwrap();
    start.unwrap().unwrap()
}

#[tokio::test]
async fn reader_only_start_registers_one_worker_after_recovery_and_deregisters_it() {
    let writer = ConfigDatabase::open(vec![String::from(
        r#"CREATE TABLE "LiteLLM_ProxyWorkerHeartbeat" (worker_id TEXT PRIMARY KEY, hostname TEXT, last_heartbeat_at TIMESTAMP)"#,
    )]).await;
    let reader = ConfigDatabase::open(Vec::new()).await;
    let control = writer.handle.store.session().await.unwrap();
    let flags = Arc::new(Availability::default());
    let opened = open_while_writer_refuses(&writer, &reader, &flags).await;
    assert!(flags.writer_unavailable.load(Ordering::SeqCst));
    let pool = &opened.running.pool.as_ref().unwrap().writer;
    control.batch_execute(r#"INSERT INTO "LiteLLM_ProxyWorkerHeartbeat" VALUES ('stale', 'old', NOW() - INTERVAL '1 day')"#).await.unwrap();
    assert_eq!(
        pool.count_live_workers(180.0).await.unwrap(),
        vec![Some(0_i32)]
    );
    let heartbeat =
        PostgresHeartbeat::new(opened.handle.clone(), None, &SystemWorkerIdentity).unwrap();
    heartbeat.beat().await;
    heartbeat.beat().await;
    assert_eq!(heartbeat_rows(&control).await, 1);
    assert_eq!(
        pool.count_live_workers(180.0).await.unwrap(),
        vec![Some(1_i32)]
    );
    opened.lifecycle.stop().await;
    heartbeat.deregister().await;
    opened.running.shutdown().await;
    assert_eq!(heartbeat_rows(&control).await, 0);
    drop(control);
    reader.close().await;
    writer.close().await;
}

#[tokio::test]
async fn recovery_declines_during_replacement_and_after_generation_changes() {
    let fixture = provision_fixture(Vec::new()).await;
    let pool = Arc::new(
        NativePoolProvider
            .build(&fixture.options.url, None)
            .unwrap(),
    );
    let generation = pool_generation(pool);
    assert!(generation.recovery_pool(Some(0)).is_some());
    assert!(generation.recovery_pool(Some(1)).is_none());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled = SecretString::from(database_url(listener.local_addr().unwrap().port()));
    let mut replacing = Box::pin(recreate(&generation, &stalled, None, Some(0)));
    assert!(replacing.as_mut().now_or_never().is_none());
    assert!(generation.recovery_pool(Some(0)).is_none());
    drop(replacing);
    assert!(
        recreate(&generation, &fixture.options.url, None, Some(0))
            .await
            .unwrap()
    );
    assert!(generation.recovery_pool(Some(0)).is_none());
    assert!(generation.recovery_pool(Some(1)).is_some());
    generation.observe().handle.unwrap().close();
    generation.shutdown().await;
    fixture.close_async().await.unwrap();
}

async fn current_database(store: &PostgresStore) -> String {
    let session = store.session().await.unwrap();
    let row = session
        .query_one("SELECT current_database()::text", &[])
        .await
        .unwrap();
    drop(session);
    row.get(0)
}

#[tokio::test]
async fn open_database_opens_the_read_replica_from_the_environment() {
    let writer = provision_fixture(Vec::new()).await;
    let replica = ConfigDatabase::open(Vec::new()).await;
    let writer_url = writer.options.url.expose_secret();
    let replica_url = replica.fixture.options.url.expose_secret();
    let replica_name = replica.fixture.options.config.get_dbname().unwrap();
    let environment = environment_map(&[
        ("DATABASE_URL", writer_url),
        ("DATABASE_URL_READ_REPLICA", replica_url),
    ]);
    let config = load_config("", &[]);
    let availability = Arc::new(Availability::default());
    let opened = open_database(
        &config,
        &environment,
        None,
        availability,
        lifecycle_inputs(),
    )
    .await
    .unwrap()
    .unwrap();
    let pools = opened.running.pool.as_ref().unwrap();
    let reader = pools.reader.as_ref().expect("the replica opens");
    assert_eq!(current_database(&reader.pool.store()).await, replica_name);
    assert_eq!(current_database(opened.client().reader).await, replica_name);
    assert!(
        !opened
            .handle
            .availability
            .reader_unavailable
            .load(Ordering::SeqCst)
    );
    let reader_pool = Arc::clone(&reader.pool);
    close_opened(opened, writer).await;
    assert!(!reader_pool.is_connected());
    replica.close().await;
}

#[tokio::test]
async fn open_database_hands_the_reader_store_to_the_handle() {
    let writer = provision_fixture(Vec::new()).await;
    let replica = ConfigDatabase::open(Vec::new()).await;
    let replica_name = replica.fixture.options.config.get_dbname().unwrap();
    let opened = open_with_replica(&writer, replica.fixture.options.url.expose_secret()).await;
    assert_eq!(current_database(&opened.handle.reader).await, replica_name);
    assert!(!Arc::ptr_eq(&opened.handle.reader, &opened.handle.store));
    close_opened(opened, writer).await;
    replica.close().await;
    let alone_writer = provision_fixture(Vec::new()).await;
    let alone = open_with_replica(&alone_writer, "").await;
    assert!(Arc::ptr_eq(&alone.handle.reader, &alone.handle.store));
    close_opened(alone, alone_writer).await;
}

#[tokio::test]
async fn open_database_opens_no_read_replica_for_an_empty_url() {
    let writer = provision_fixture(Vec::new()).await;
    let empty = environment_map(&[
        ("DATABASE_URL", writer.options.url.expose_secret()),
        ("DATABASE_URL_READ_REPLICA", ""),
    ]);
    let alone = open_database(
        &load_config("", &[]),
        &empty,
        None,
        Arc::new(Availability::default()),
        lifecycle_inputs(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(alone.running.pool.as_ref().unwrap().reader.is_none());
    assert!(ptr::eq(alone.client().reader, alone.handle.store.as_ref()));
    close_opened(alone, writer).await;
}

#[tokio::test]
async fn open_database_fails_on_conflicting_token_switches() {
    let pairs = [
        (
            "DATABASE_URL",
            "postgresql://user:password@db.example.com/proxy",
        ),
        ("IAM_TOKEN_DB_AUTH", "true"),
        ("AZURE_POSTGRESQL_AUTH", "true"),
    ];
    let result = open_database(
        &load_config("", &pairs),
        &environment_map(&pairs),
        None,
        Arc::new(Availability::default()),
        lifecycle_inputs(),
    )
    .await;
    let Err(DatabaseStepError::Prepare(DatabasePrepareError::TokenAuth(
        ProductionTokenError::Strategy {
            source: DatabaseTokenError::Conflict { message },
        },
    ))) = result
    else {
        panic!(
            "conflicting database token switches fail during preparation with the conflict cause"
        );
    };
    assert!(message.contains("IAM_TOKEN_DB_AUTH and AZURE_POSTGRESQL_AUTH are both enabled"));
}

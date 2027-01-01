use std::collections::BTreeMap;
use std::io::{Result as IoResult, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::lifespan::router_boot::tests::support::test_client;
use async_trait::async_trait;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::disk::Clock as CacheClock;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::catalog_source::LOCAL_MODEL_COST_MAP_ENV;
use betterlite_config::sections::prometheus_budget_refresh::Settings as PrometheusBudgetSettings;
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_config::spend_queue::SpendQueueSettings;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::HealthFailureReporter;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{NoPodLockEventSink, PodLockManager};
use betterlite_db::redis_spend::events::NoRedisBufferEventSink;
use betterlite_db::spend_batches::StatementLimits;
use betterlite_db::spend_flush::monitor::SpendMonitorSettings;
use betterlite_db::spend_queues::events::NoSpendQueueEventSink;
use betterlite_db::spend_writer::NoSpendWriterFailureSink;
use betterlite_db::spend_writer::settings::SpendWriterSettings;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_BUDGET_NAME;
use betterlite_logging::logging_service_events::clock::SystemClock as EventSystemClock;
use betterlite_logging::logging_service_events::sink::TracingSink;
use betterlite_models::capture_rate::settings::SpendCaptureRateCheckSettings;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::savings_pricing::context::ModelIdentity;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_prompts::redis_semantic_cache::ports::SemanticIndexConnector;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_redis::redis_live_client::credentials::{
    RedisCredentialError, RedisCredentialSource, RedisCredentials,
};
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::cache::{
    CacheAttachTargets, CacheRuntime, CacheRuntimeEnv, ConfigCacheSlot,
};
use betterlite_server::spend::runtime::parts::SpendRuntimeParts;
use betterlite_server::spend::runtime::pricing::{PriceFuture, SpendPricingSource};
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSettings};
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_management::jobs::ptu::PtuRollupRegistration;
use betterlite_server_ops::coord_redis_boot::attach::{ConfigCacheTarget, UsageCacheTarget};
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::database_startup::state::DatabaseState;
use betterlite_server_ops::semantic_cache::SemanticBackend;
use betterlite_test_ports::refused_port::RefusedPort;
use clap::Parser;
use futures_util::future::ready;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::watch;
use tokio::task::{JoinSet, yield_now};
use tokio_postgres::types::{FromSql, ToSql};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::reload;
use uuid::Uuid;

use crate::background_jobs::BackgroundJobInputs;
use crate::background_jobs::MODEL_INFO_REFRESH_JOB_ID;
use crate::background_jobs::inputs::{
    BackgroundJobHandles, CurrentGeneralSettings, LockedJobFactory, PrometheusBudget,
};
use crate::background_jobs::ports::{
    AuthInvalidation, CaptureRateJobs, DbObjectReloads, DeploymentSyncSteps, ExportJob,
    GatewayFlush, PtuRollupJobs, SpendExportKind, SpendExportSetup, SpendExports, SpendLockManager,
    StartTask, TuningGate, VantageSetup, WorkerHeartbeat,
};
use crate::deployment_sync::ports::{ConfigParamError, ConfigParams, DatabaseHandle};
use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::triggers::IntervalTrigger;
use crate::job_scheduler::{
    BoxFuture, JobFn, JobSpec, ProxyScheduler, SystemClock as JobSystemClock,
};
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::ports::{DatabaseSetupInputs, Env, StartupSteps as _};
use crate::lifespan::production::{ProductionStartup, StartupResources};
use crate::proxy_state::ProxyState;
use crate::scheduled_job_stagger::NextRunTime;
use crate::startup_checks::database_steps::settings::StartupMasterKey;
use crate::startup_checks::database_steps::{OpenDatabase, RedisWiringInputs, build_redis_wiring};
use crate::startup_checks::error::StartupCheckError;

const SQL_INSERT_CONFIG: &str = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES ('general_settings', $1::text::jsonb)"#;
const SQL_DELETE_CONFIG: &str =
    r#"DELETE FROM "LiteLLM_Config" WHERE param_name = 'general_settings'"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["production-tests"])
        .url
        .map(SecretString::from)
}

pub(super) async fn provision() -> PostgresFixture {
    let configured = test_url();
    PostgresFixture::provision_with_statements(configured.as_ref(), Vec::new())
        .resolve()
        .await
        .unwrap()
}

pub(super) fn environment_map(pairs: &[(&str, &str)]) -> Env {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

pub(super) fn database_environment(fixture: &PostgresFixture) -> Env {
    environment_map(&[("DATABASE_URL", fixture.options.url.expose_secret())])
}

pub(super) fn load_config(source: &str, pairs: &[(&str, &str)]) -> Config {
    let mut lookup = pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<String, String>>();
    // ProductionStartup seeds the cost map at start, so a case reads the bundled map instead of reaching GitHub
    lookup.insert(LOCAL_MODEL_COST_MAP_ENV.to_owned(), "True".to_owned());
    ConfigLoader { lookup }.load(source).unwrap()
}

pub(super) fn reporter() -> Arc<dyn HealthFailureReporter> {
    Arc::new(DbFailureAlerts::default())
}

pub(super) fn setup_inputs<'run>(
    config: &'run Config,
    env: &'run Env,
    lookup: &'run SecretLookup,
) -> DatabaseSetupInputs<'run> {
    DatabaseSetupInputs {
        config,
        env,
        lookup,
        master_key: StartupMasterKey::Resolve,
        reporter: reporter(),
        state: Arc::new(ProxyState::default()),
        availability: Arc::new(Availability::default()),
    }
}

pub(super) fn gateway_cache() -> Arc<GatewayAuthCache> {
    let config = load_config("", &[]);
    Arc::new(GatewayAuthCache::build_shared(&config.sections.auth_cache).unwrap())
}

pub(super) fn detached_startup() -> ProductionStartup {
    let (layer, handle) = reload::Layer::new(Targets::new());
    drop(layer);
    ProductionStartup::new(handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coordination_selection_rebinds_the_semantic_redis_origin() {
    use crate::lifespan::ports::UsageRedisInputs;
    use crate::lifespan::router_boot::tests::support::{BootEnv, config_with_lookup, environment};

    let configured = RedisRecording::listen().await;
    let fallback = RedisRecording::listen().await;
    let variables = [("REDIS_URL", fallback.url.as_str())];
    let source = format!(
        "general_settings:\n  coordination_redis: {{url: '{}'}}\n\
        litellm_settings:\n  cache: true\n  cache_params: {{type: redis-semantic, redis_url: '{}', similarity_threshold: 1}}\n",
        configured.url, fallback.url,
    );
    let config = config_with_lookup(&source, &variables);
    let mut env = BootEnv::new(environment(&variables));
    Arc::get_mut(&mut env.wiring).unwrap().factory =
        Arc::new(LiveClientFactory::new(Some(Arc::new(TestRedisCredentials))));
    let boot = env.boot(&config).await.unwrap();
    let before = semantic_connector(&boot.runtime);
    let usage = detached_startup()
        .select_usage_redis(UsageRedisInputs {
            db: None,
            config: &config,
            secrets: &env.live_secrets,
            previous: boot.usage_redis.as_ref(),
            targets: Some(&boot.runtime.reinit.attach),
            factory: &env.wiring.factory,
        })
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&usage, &boot.runtime.usage_redis().unwrap()));
    assert_redis_selection(before.as_ref(), &configured, &fallback, 1).await;
    let after = reload_semantic_connector(&boot.runtime, &fallback.url);
    assert!(!Arc::ptr_eq(&before, &after));
    assert_redis_selection(after.as_ref(), &configured, &fallback, 2).await;
}

fn semantic_connector(runtime: &CacheRuntime) -> Arc<dyn SemanticIndexConnector> {
    let backend = runtime.slot.snapshot().unwrap().1.unwrap();
    let SemanticBackend::Redis(cache, _) = backend.as_ref() else {
        panic!("expected Redis semantic cache");
    };
    Arc::clone(&cache.connector)
}

fn reload_semantic_connector(runtime: &CacheRuntime, url: &str) -> Arc<dyn SemanticIndexConnector> {
    use betterlite_server_ops::cache_settings_update::manager::CacheReinit as _;

    let params = serde_json::from_str(&format!(
        r#"{{"type":"redis-semantic","redis_url":"{url}","similarity_threshold":1}}"#
    ))
    .unwrap();
    runtime.reinit.init_cache(&params).unwrap();
    semantic_connector(runtime)
}

async fn assert_redis_selection(
    connector: &dyn SemanticIndexConnector,
    configured: &RedisRecording,
    fallback: &RedisRecording,
    expected_connections: usize,
) {
    connector
        .connect(&fallback.url)
        .await
        .unwrap()
        .ft_info("books")
        .await
        .unwrap();
    connector
        .connect(&configured.url)
        .await
        .unwrap()
        .ft_info("books")
        .await
        .unwrap();
    assert!(fallback.auth.lock().unwrap().is_empty());
    // redis-rs can replay the handshake credential when it subscribes for refresh on the same socket.
    let auth = configured.auth.lock().unwrap();
    assert_eq!(auth.len(), expected_connections);
    assert!(
        auth.values()
            .flatten()
            .all(|args| args.as_slice() == ["cache-service", "coordination-token"])
    );
}

struct TestRedisCredentials;

impl RedisCredentialSource for TestRedisCredentials {
    fn fetch(&self) -> Result<RedisCredentials, RedisCredentialError> {
        Ok(RedisCredentials {
            username: Some("cache-service".to_owned()),
            password: SecretString::from("coordination-token"),
        })
    }

    fn refresh_after(&self) -> Duration {
        Duration::from_secs(3600)
    }
}

type RedisAuth = BTreeMap<SocketAddr, Vec<Vec<String>>>;

struct RedisRecording {
    url: String,
    auth: Arc<Mutex<RedisAuth>>,
    _servers: JoinSet<()>,
}

impl RedisRecording {
    async fn listen() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let auth = Arc::new(Mutex::new(BTreeMap::new()));
        let mut servers = JoinSet::new();
        servers.spawn(record_redis_connections(listener, Arc::clone(&auth)));
        Self {
            url,
            auth,
            _servers: servers,
        }
    }
}

async fn record_redis_connections(listener: TcpListener, auth: Arc<Mutex<RedisAuth>>) {
    let mut connections = JoinSet::new();
    while let Ok((stream, peer)) = listener.accept().await {
        let wire = Arc::clone(&auth);
        connections.spawn(async move { redis_wire(stream, peer, wire.as_ref()).await.unwrap() });
    }
}

async fn redis_wire(stream: TcpStream, peer: SocketAddr, auth: &Mutex<RedisAuth>) -> IoResult<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    while reader.read_line(&mut line).await? != 0 {
        let count = line.strip_prefix('*').unwrap().trim_end().parse().unwrap();
        let args = redis_args(&mut reader, count).await?;
        let reply = match args[0].as_str() {
            "AUTH" => {
                auth.lock()
                    .unwrap()
                    .entry(peer)
                    .or_default()
                    .push(args[1..].to_vec());
                "+OK\r\n"
            }
            "PING" => "+PONG\r\n",
            "FT.INFO" => "*0\r\n",
            _ => "+OK\r\n",
        };
        reader.get_mut().write_all(reply.as_bytes()).await?;
        line.clear();
    }
    Ok(())
}

async fn redis_args(reader: &mut BufReader<TcpStream>, count: usize) -> IoResult<Vec<String>> {
    let mut args = Vec::with_capacity(count);
    let mut line = String::new();
    for _ in 0..count {
        assert_ne!(reader.read_line(&mut line).await?, 0);
        assert!(line.starts_with('$'));
        line.clear();
        assert_ne!(reader.read_line(&mut line).await?, 0);
        args.push(line.trim_end_matches("\r\n").to_owned());
        line.clear();
    }
    Ok(args)
}

pub(super) fn empty_resources() -> StartupResources {
    StartupResources::default()
}

pub(super) fn empty_handle() -> DatabaseHandle {
    let store = Arc::new(PostgresStore { pool: None });
    DatabaseHandle {
        reader: Arc::clone(&store),
        store,
        availability: Arc::new(Availability::default()),
        reconnect: None,
    }
}

pub(super) fn no_agents() -> Arc<AgentRegistry> {
    Arc::new(AgentRegistry::default())
}

pub(super) fn live_secrets(env: Env) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(secret_lookup()),
        environment: Arc::new(AsyncMutex::new(env)),
    }
}

pub(super) fn secret_lookup() -> SecretLookup {
    SecretLookup::environment_only()
}

pub(super) fn redis_factory() -> Arc<LiveClientFactory> {
    Arc::new(LiveClientFactory::new(None))
}

pub(super) async fn open_fixture() -> (PostgresFixture, OpenDatabase) {
    let fixture = provision().await;
    let environment = database_environment(&fixture);
    let config = load_config("", &[]);
    let startup = detached_startup();
    let lookup = secret_lookup();
    let opened = startup
        .database_setup(setup_inputs(&config, &environment, &lookup))
        .await
        .unwrap()
        .expect("the database opens");
    (fixture, opened)
}

pub(super) async fn close_opened(opened: OpenDatabase, fixture: PostgresFixture) {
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

pub(super) async fn execute_sql(store: &PostgresStore, sql: &str, params: &[&(dyn ToSql + Sync)]) {
    let session = store.session().await.unwrap();
    session.execute(sql, params).await.unwrap();
}

pub(super) async fn batch_execute(store: &PostgresStore, sql: &str) {
    let session = store.session().await.unwrap();
    session.batch_execute(sql).await.unwrap();
}

pub(super) async fn query_value<T>(store: &PostgresStore, sql: &str, id: &str) -> T
where
    T: for<'row> FromSql<'row>,
{
    let session = store.session().await.unwrap();
    session.query_one(sql, &[&id]).await.unwrap().get(0)
}

pub(super) async fn set_general_settings(store: &PostgresStore, payload: &str) {
    execute_sql(store, SQL_DELETE_CONFIG, &[]).await;
    execute_sql(store, SQL_INSERT_CONFIG, &[&payload]).await;
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn contents(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).unwrap()
    }
}

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl<'writer> MakeWriter<'writer> for LogBuffer {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

pub(super) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_writer(buffer.clone())
        .with_max_level(Level::TRACE)
        .without_time()
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    (buffer, guard)
}

pub(super) fn config_with_general(config: &mut Config, fields: ConfigObject) {
    config_with_section(config, "general_settings", fields);
}

pub(super) fn config_with_general_document(config: &mut Config, fields: ConfigObject) {
    config.document.general_settings = fields;
}

pub(super) fn config_with_litellm(config: &mut Config, fields: ConfigObject) {
    config_with_section(config, "litellm_settings", fields);
}

fn config_with_section(config: &mut Config, key: &str, fields: ConfigObject) {
    drop(
        config
            .document
            .values
            .insert(key.to_owned(), ConfigValue::Object(fields)),
    );
}

pub(super) fn refused_redis_environment(port: u16) -> Env {
    environment_map(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", &port.to_string()),
        ("REDIS_SOCKET_TIMEOUT", "1.5"),
    ])
}

fn buffer_config(flag: Option<ConfigValue>) -> Config {
    let mut config = load_config(
        "litellm_settings:\n  default_redis_ttl: 120\n",
        &[("DEFAULT_REDIS_MAJOR_VERSION", "6")],
    );
    if let Some(value) = flag {
        let general = ConfigObject::from([("use_redis_transaction_buffer".to_owned(), value)]);
        config_with_general(&mut config, general);
    }
    config
}

pub(super) fn buffer_enabled_config() -> Config {
    buffer_config(Some(ConfigValue::Bool(true)))
}

pub(super) fn buffer_disabled_config() -> Config {
    buffer_config(Some(ConfigValue::Bool(false)))
}

pub(super) fn buffer_default_config() -> Config {
    buffer_config(None)
}

pub(super) fn background_health_check_config() -> Config {
    load_config("general_settings:\n  background_health_checks: true\n", &[])
}

pub(super) fn refused_port() -> RefusedPort {
    RefusedPort::bind().unwrap()
}

struct ZeroInFlight;

impl InFlightCounter for ZeroInFlight {
    fn in_flight_requests(&self) -> u64 {
        0_u64
    }
}

pub(super) fn shutdown_state() -> ShutdownState {
    ShutdownState::new(Arc::new(ZeroInFlight), Duration::from_millis(1))
}

pub(super) fn empty_running() -> Running {
    let state = DatabaseState { configured: false };
    Running {
        state,
        startup: None,
        refresh: None,
        pool: None,
    }
}

pub(super) fn cache_tracker() -> CacheWriteTracker {
    CacheWriteTracker {
        tasks: TaskTracker::new(),
        cancellation: CancellationToken::new(),
    }
}

pub(super) fn active_registry() -> Arc<ActiveRecorderRegistry> {
    Arc::new(ActiveRecorderRegistry::default())
}

pub(super) fn job_defaults() -> JobDefaults {
    JobDefaults {
        coalesce: true,
        misfire_grace_seconds: 3600,
        max_instances: 1,
    }
}

pub(super) fn scheduler() -> ProxyScheduler {
    ProxyScheduler::new(job_defaults(), Arc::new(JobSystemClock))
}

pub(super) fn noop_job() -> JobFn {
    Arc::new(|| -> BoxFuture<'static, ()> { Box::pin(async {}) })
}

pub(super) fn add_refresh_job(scheduler: &mut ProxyScheduler) {
    let spec = JobSpec {
        id: MODEL_INFO_REFRESH_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger { seconds: 300 }),
        run: noop_job(),
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: None,
        max_instances: Some(1),
    };
    scheduler.add_job(spec).unwrap();
}

struct DetachedUsage;

impl UsageCacheTarget for DetachedUsage {
    fn attach_redis(&self, _redis: Arc<RedisCache>, _default_ttl: Option<f64>) {}
}

struct DetachedConfig;

impl ConfigCacheTarget for DetachedConfig {
    fn replace_redis(&self, _redis: Arc<RedisCache>) {}
}

impl ConfigCacheSlot for DetachedConfig {
    fn has_redis(&self) -> bool {
        false
    }

    fn as_target(&self) -> &dyn ConfigCacheTarget {
        self
    }
}

pub(super) fn cache_runtime() -> Arc<CacheRuntime> {
    let config = load_config("", &[]);
    let wiring = build_redis_wiring(
        &config,
        RedisWiringInputs {
            factory: Arc::new(LiveClientFactory::new(None)),
            sink: Arc::new(TracingSink),
            success_clock: Arc::new(EventSystemClock),
            call_ids: Arc::new(|| String::from("test-call")),
            breaker_clock: Arc::new(|| Duration::ZERO),
        },
    )
    .unwrap();
    let usage: Arc<dyn UsageCacheTarget + Send + Sync> = Arc::new(DetachedUsage);
    let config_target: Arc<dyn ConfigCacheSlot + Send + Sync> = Arc::new(DetachedConfig);
    let attach = CacheAttachTargets {
        spend_counter: Arc::clone(&usage),
        cli_sso: Arc::clone(&usage),
        config: config_target,
        auth: usage,
    };
    let clock: CacheClock = Arc::new(|| 0.0_f64);
    let env = CacheRuntimeEnv {
        environment: BTreeMap::new(),
        secrets: LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
        },
        wiring: Arc::new(wiring),
        router: Arc::new(RouterHandle::default()),
        enable_redis_auth_cache: false,
        clock,
    };
    let deps = env.semantic_deps(test_client(), None);
    Arc::new(CacheRuntime::new(None, attach, env, deps))
}

struct TestPricing {
    lookup: NoPrices,
    zone: TimeZoneDatabase,
}

struct NoPrices;

impl PriceLookup for NoPrices {
    fn effective_model_info(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        None
    }

    fn raw_cost_map_entry(&self, _key: &str) -> Option<PriceRecord> {
        None
    }

    fn effective_priced_model(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        None
    }
}

impl SpendPricingSource for TestPricing {
    fn resolve_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<ModelIdentity> {
        Some(ModelIdentity {
            model: model.to_owned(),
            provider: custom_llm_provider.unwrap_or_default().to_owned(),
        })
    }

    fn deployment_price(&self, _deployment_id: Option<&str>, _model: &str) -> PriceFuture<'_> {
        Box::pin(ready(None::<PricedModel>))
    }

    fn public_lookup(&self) -> &dyn PriceLookup {
        &self.lookup
    }

    fn zone(&self) -> &TimeZoneDatabase {
        &self.zone
    }
}

const STATEMENT_LIMITS: StatementLimits = StatementLimits {
    max_bytes: 2_000_000,
    max_rows: 100,
};

pub(super) fn spend_runtime(
    use_redis: bool,
    disable_spend_logs: Option<bool>,
) -> Arc<SpendRuntime> {
    let settings = SpendRuntimeSettings {
        writer: SpendWriterSettings {
            disable_spend_updates: false,
            disable_spend_logs,
            max_budget: Decimal::ZERO,
            proxy_budget_name: LITELLM_PROXY_BUDGET_NAME.to_owned(),
        },
        queue: SpendQueueSettings {
            queue_capacity: 1000,
            aggregation_threshold: 800,
            flush_count: 1000,
            default_lock_ttl_seconds: 60,
        },
        monitor: SpendMonitorSettings::DEFAULT,
        log_queue_bytes: 1024,
        accounting_capacity: 4,
        use_redis_transaction_buffer: use_redis,
        dequeue_count: 1,
        statement_limits: STATEMENT_LIMITS,
        spend_logs_url: None,
    };
    let parts = SpendRuntimeParts {
        spend_logs: None,
        redis: None,
        pricing: Arc::new(TestPricing {
            lookup: NoPrices,
            zone: TimeZoneDatabase::none(),
        }),
        leases: Arc::new(PodLockManager::new(
            None,
            60,
            Arc::new(NoPodLockEventSink),
            PodId::try_from(Uuid::new_v4()).unwrap(),
        )),
        failures: Arc::new(NoSpendWriterFailureSink),
        queue_events: Arc::new(NoSpendQueueEventSink),
        redis_events: Arc::new(NoRedisBufferEventSink),
        tracebacks: watch::channel(TracebackPolicy::default()).1,
    };
    SpendRuntime::new(settings, parts).unwrap()
}

struct NoopHeartbeat;

#[async_trait]
impl WorkerHeartbeat for NoopHeartbeat {
    async fn beat(&self) {}

    async fn deregister(&self) {}
}

struct NoopAuthInvalidation;

impl AuthInvalidation for NoopAuthInvalidation {
    fn start(&self) {}
}

struct NoopConfigParams;

#[async_trait]
impl ConfigParams for NoopConfigParams {
    async fn prefetch(&self, _names: &[&str]) {}

    async fn read(&self, _name: &str) -> Result<Option<JsonValue>, ConfigParamError> {
        Ok(None)
    }
}

struct NoopDbObjects;

#[async_trait]
impl DbObjectReloads for NoopDbObjects {
    async fn init_mcp_servers(&self) {}

    async fn reload_search_tools(&self) {}

    async fn reload_mcp_servers(&self) {}
}

struct NoopDeploymentSync;

#[async_trait]
impl DeploymentSyncSteps for NoopDeploymentSync {
    async fn add_deployment(&self) {}

    fn start_config_sync(&self) {}
}

struct NoopExports;

#[async_trait]
impl SpendExports for NoopExports {
    async fn setup(&self) -> SpendExportSetup {
        SpendExportSetup {
            cloudzero: false,
            vantage: VantageSetup::Absent,
        }
    }

    async fn job(&self, _kind: SpendExportKind) -> Option<ExportJob> {
        None
    }

    async fn register_vantage_from_db(&self) {}
}

struct NoopCapture;

#[async_trait]
impl CaptureRateJobs for NoopCapture {
    async fn run(
        &self,
        _settings: Option<SpendCaptureRateCheckSettings>,
        _lock: Arc<dyn SpendLockManager>,
    ) {
    }
}

struct NoopPtu;

#[async_trait]
impl PtuRollupJobs for NoopPtu {
    async fn registration(&self) -> Option<PtuRollupRegistration> {
        None
    }
}

struct NoopLock;

#[async_trait]
impl SpendLockManager for NoopLock {
    async fn acquire_lock(
        &self,
        _cronjob_id: &str,
        _ttl: Option<i64>,
        _allow_reentrant: bool,
    ) -> Option<bool> {
        Some(true)
    }

    async fn release_lock(&self, _cronjob_id: &str) {}
}

pub(super) struct OkTuning;

#[async_trait]
impl TuningGate for OkTuning {
    async fn enforce(&self) -> Result<(), StartupCheckError> {
        Ok(())
    }
}

pub(super) struct FailingTuning;

#[async_trait]
impl TuningGate for FailingTuning {
    async fn enforce(&self) -> Result<(), StartupCheckError> {
        Err(StartupCheckError::BudgetDurationNotSet)
    }
}

fn noop_job_handles() -> BackgroundJobHandles {
    let tick = noop_job();
    let factory: LockedJobFactory = Arc::new(|_lock| noop_job());
    let start: StartTask = Arc::new(|| {});
    BackgroundJobHandles {
        budget_reset: Arc::clone(&factory),
        update_spend: Arc::clone(&tick),
        update_daily_tag_spend: Arc::clone(&tick),
        spend_logs_monitor: Some(start),
        periodic_reload: Arc::clone(&tick),
        fallback_stats: Arc::clone(&factory),
        cleanup: tick,
    }
}

fn noop_gateway_flush() -> GatewayFlush {
    Arc::new(
        |_accumulator: Arc<GatewayRequestAccumulator>| -> BoxFuture<'static, ()> {
            Box::pin(async {})
        },
    )
}

pub(super) fn job_inputs(tuning: Arc<dyn TuningGate>) -> BackgroundJobInputs {
    let empty = SettingsStore::from(Section::GeneralSettings);
    let live = empty.clone();
    let current_general_settings: CurrentGeneralSettings =
        Arc::new(move || -> BoxFuture<'static, SettingsStore> { Box::pin(ready(live.clone())) });
    let handles = noop_job_handles();
    let gateway_flush = noop_gateway_flush();
    BackgroundJobInputs {
        auth_invalidation: Arc::new(NoopAuthInvalidation),
        cleanup_timezone: None,
        clock: Arc::new(JobSystemClock),
        config_params: Arc::new(NoopConfigParams),
        current_general_settings,
        database: empty_handle(),
        db_object_sync: Arc::new(NoopDbObjects),
        defaults: job_defaults(),
        deployment_sync: Arc::new(NoopDeploymentSync),
        environment: BTreeMap::new(),
        gateway_flush,
        gateway_requests: Arc::new(GatewayRequestAccumulator::default()),
        general_settings: empty,
        handles,
        heartbeat: Arc::new(NoopHeartbeat),
        prometheus_budget: PrometheusBudget {
            settings: PrometheusBudgetSettings::default(),
            refresh: None,
        },
        ptu_rollup: Arc::new(NoopPtu),
        router: Arc::new(RouterHandle::default()),
        current_environment: Arc::default(),
        current_alerting: Arc::new(|| None),
        slack_alerting: None,
        spend_capture_rate: Arc::new(NoopCapture),
        spend_exports: Arc::new(NoopExports),
        spend_lock: Arc::new(NoopLock),
        stagger: StaggerSettings::default(),
        stagger_identity: "test-identity".to_owned(),
        timezones: TimeZoneDatabase::none(),
        tuning,
    }
}

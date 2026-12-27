#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as StdError;
use std::fmt::Debug;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::audit_events::Settings as AuditSettings;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_config::types::RouterSettings;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::redis_failure_policy::Settings as PolicySettings;
use betterlite_router::routing_state_store::BreakerClock;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_test_ports::refused_port::RefusedPort;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;
use tokio_postgres::NoTls;
use tracing::field::{Field, Visit};
use tracing::subscriber::{set_default, with_default};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

use crate::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackFuture, AuditCallbackRegistry,
    AuditLogCallback, AuditTaskSpawner,
};
use crate::audit_events::record::AuditLogRecord;
use crate::audit_events::settings::ConfiguredAuditSettings;
use crate::audit_events::sink::{
    AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use crate::cache_settings_update::manager::CacheParams;
use crate::config_fields::ConfigFieldState;
use crate::config_fields::litellm_fields::UiLitellmField;
use crate::config_fields::ports::{
    ConfigFieldDatabase, ConfigFieldRowError, ConfigFieldRows, ConfigFieldRuntime,
};
use crate::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use crate::coord_redis_boot::attach::{ConfigCacheTarget, UsageCacheTarget};
use crate::proxy_config_state::database::{ConfigStateDatabase, SectionWrite};
use crate::proxy_config_state::error::ConfigStateError;
use crate::proxy_config_state::snapshot::ConfigWithBaseline;
use crate::proxy_config_state::state::ProxyConfigState;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;
use crate::redis_cache_wiring::build::{RedisCacheRequest, RedisCacheWiring};
use crate::shared_ports::cache::params::redis_overrides;
use crate::shared_ports::cache::{
    CacheAttachTargets, CacheRuntime, CacheRuntimeEnv, ConfigCacheSlot,
};
use betterlite_server_ops::plugin_routes::config::PluginRegistry;

pub(crate) fn value(source: &str) -> JsonValue {
    serde_json::from_str(source).expect("a JSON value")
}

pub(crate) fn object(source: &str) -> BTreeMap<String, JsonValue> {
    serde_json::from_str(source).expect("a JSON object")
}

pub(crate) fn state(general: &str, store_model_in_db: bool) -> ProxyConfigState {
    let mut state =
        ProxyConfigState::new(PathBuf::from("/nonexistent/config.yaml"), store_model_in_db);
    state.general_settings.load_yaml(object(general));
    state
}

pub(crate) fn state_with_general(general: &str) -> ProxyConfigState {
    state(general, true)
}

pub(crate) fn dead_store() -> PostgresStore {
    PostgresStore { pool: None }
}

#[derive(Default)]
pub(crate) struct StoredRows {
    rows: Mutex<BTreeMap<String, JsonValue>>,
}

impl StoredRows {
    pub(crate) fn set(&self, name: &str, value: JsonValue) {
        self.rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned(), value);
    }
}

#[async_trait]
impl ConfigFieldRows for StoredRows {
    async fn config_param(&self, name: &str) -> Result<Option<JsonValue>, ConfigFieldRowError> {
        Ok(self
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned())
    }
}

#[derive(Default)]
pub(crate) struct Store {
    inserted: Mutex<Vec<(String, JsonValue)>>,
    failure: Mutex<Option<ConfigStateError>>,
}

impl Store {
    pub(crate) fn inserted_rows(&self) -> Vec<(String, JsonValue)> {
        self.inserted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn fail(&self, source: ConfigStateError) {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(source);
    }
}

#[async_trait]
impl ConfigStateDatabase for Store {
    fn seal_environment(
        &self,
        values: &BTreeMap<String, JsonValue>,
    ) -> Result<BTreeMap<String, JsonValue>, ConfigStateError> {
        Ok(values.clone())
    }

    async fn merge_section(
        &self,
        _write: &SectionWrite,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, ConfigStateError> {
        Ok(None)
    }

    async fn insert_config(&self, rows: &[(String, JsonValue)]) -> Result<(), ConfigStateError> {
        let failure = self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(source) = failure {
            return Err(source);
        }
        self.inserted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(rows.iter().cloned());
        Ok(())
    }

    async fn merge_environment_variables(
        &self,
        _sealed: &BTreeMap<String, JsonValue>,
        _deleted: &BTreeSet<String>,
    ) -> Result<(), ConfigStateError> {
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct RecordingRuntime;

impl ConfigFieldRuntime for RecordingRuntime {
    fn ui_litellm_field(&self, _field: UiLitellmField) -> JsonValue {
        JsonValue::Null
    }

    fn set_ui_litellm_field(&self, _field: UiLitellmField, _value: JsonValue) {}

    fn apply_ssrf_settings(&self, _general_settings: &BTreeMap<String, JsonValue>) {}
}

pub(crate) struct Overlay {
    config: ConfigWithBaseline,
    serve_error: Option<ConfigOverlayPortError>,
    served: Mutex<Vec<Vec<JsonValue>>>,
}

impl Overlay {
    pub(crate) fn working() -> Self {
        Self {
            config: ConfigWithBaseline::from_values(BTreeMap::new()),
            serve_error: None,
            served: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn unavailable() -> Self {
        Self {
            config: ConfigWithBaseline::from_values(BTreeMap::new()),
            serve_error: Some(ConfigOverlayPortError::DatabaseUnavailable),
            served: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn reloading() -> Self {
        Self {
            config: ConfigWithBaseline::from_values(BTreeMap::new()),
            serve_error: Some(ConfigOverlayPortError::Reload),
            served: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn served_lists(&self) -> Vec<Vec<JsonValue>> {
        self.served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ConfigOverlayPort for Overlay {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        Ok(self.config.clone())
    }

    async fn serve_pass_through_endpoints(
        &self,
        db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        self.served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(db_endpoints.to_vec());
        match &self.serve_error {
            None => Ok(()),
            Some(ConfigOverlayPortError::DatabaseUnavailable) => {
                Err(ConfigOverlayPortError::DatabaseUnavailable)
            }
            Some(ConfigOverlayPortError::Reload) => Err(ConfigOverlayPortError::Reload),
            Some(ConfigOverlayPortError::PassThrough) => Err(ConfigOverlayPortError::PassThrough),
        }
    }
}

#[derive(Default)]
pub(crate) struct RecordingRepository {
    inserted: Mutex<Vec<AuditLogRecord>>,
}

impl RecordingRepository {
    pub(crate) fn inserted(&self) -> Vec<AuditLogRecord> {
        self.inserted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl AuditLogRepository for RecordingRepository {
    fn available(&self) -> bool {
        true
    }

    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.inserted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.clone());
        Ok(())
    }
}

struct NoCallbacks;

impl AuditCallbackRegistry for NoCallbacks {
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }

    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
    }
}

struct DroppingSpawner;

impl AuditTaskSpawner for DroppingSpawner {
    fn spawn(&self, task: AuditCallbackFuture) {
        drop(task);
    }
}

pub(crate) fn audit_sink(repository: &Arc<RecordingRepository>) -> AuditEventSink {
    let settings = ConfiguredAuditSettings {
        config: AuditSettings {
            store_audit_logs: Some(true),
            store_audit_logs_env: None,
            audit_log_callbacks: Vec::new(),
            s3_audit_callback_params: None,
        },
        callbacks: Vec::new(),
    };
    let dispatcher = AuditCallbackDispatcher::new(Arc::new(NoCallbacks), Arc::new(DroppingSpawner));
    AuditEventSink {
        settings: Arc::new(settings),
        callbacks: Arc::new(dispatcher),
        repository: Arc::<RecordingRepository>::clone(repository),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| "audit-id".to_owned()),
    }
}

pub(crate) struct SettingsFakes {
    pub(crate) rows: Arc<StoredRows>,
    pub(crate) store: Arc<Store>,
    pub(crate) overlay: Arc<Overlay>,
    pub(crate) repository: Arc<RecordingRepository>,
    pub(crate) database: Option<ConfigFieldDatabase>,
    pub(crate) runtime: Arc<dyn ConfigFieldRuntime>,
    pub(crate) plugins: Arc<PluginRegistry>,
}

pub(crate) fn settings_fakes(with_database: bool, overlay: Overlay) -> SettingsFakes {
    let rows = Arc::new(StoredRows::default());
    let store = Arc::new(Store::default());
    let repository = Arc::new(RecordingRepository::default());
    let database = with_database.then(|| ConfigFieldDatabase {
        rows: Arc::<StoredRows>::clone(&rows),
        store: Arc::<Store>::clone(&store),
    });
    SettingsFakes {
        rows,
        store,
        overlay: Arc::new(overlay),
        repository,
        database,
        runtime: Arc::new(RecordingRuntime),
        plugins: Arc::new(PluginRegistry::default()),
    }
}

pub(crate) fn config_field_state(fakes: &SettingsFakes, general: &str) -> ConfigFieldState {
    ConfigFieldState {
        config: Arc::new(AsyncMutex::new(state_with_general(general))),
        database: fakes.database.clone(),
        runtime: Arc::clone(&fakes.runtime),
        plugins: Arc::clone(&fakes.plugins),
        audit: Arc::new(audit_sink(&fakes.repository)),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AttachCall {
    Attached { default_ttl: Option<f64> },
    Replaced,
}

pub(crate) struct Recorded {
    pub(crate) call: AttachCall,
    pub(crate) redis: Arc<RedisCache>,
}

#[derive(Default)]
pub(crate) struct RecordingTarget {
    calls: Mutex<Vec<Recorded>>,
}

impl RecordingTarget {
    pub(crate) fn calls(&self) -> Vec<AttachCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|recorded| recorded.call.clone())
            .collect()
    }

    pub(crate) fn caches(&self) -> Vec<Arc<RedisCache>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|recorded| Arc::clone(&recorded.redis))
            .collect()
    }

    fn record(&self, call: AttachCall, redis: Arc<RedisCache>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Recorded { call, redis });
    }
}

impl UsageCacheTarget for RecordingTarget {
    fn attach_redis(&self, redis: Arc<RedisCache>, default_ttl: Option<f64>) {
        self.record(AttachCall::Attached { default_ttl }, redis);
    }
}

pub(crate) struct RecordingConfigSlot {
    pub(crate) target: RecordingTarget,
    pub(crate) has_redis: bool,
}

impl RecordingConfigSlot {
    pub(crate) fn new(has_redis: bool) -> Self {
        Self {
            target: RecordingTarget::default(),
            has_redis,
        }
    }
}

impl ConfigCacheTarget for RecordingConfigSlot {
    fn replace_redis(&self, redis: Arc<RedisCache>) {
        self.target.record(AttachCall::Replaced, redis);
    }
}

impl ConfigCacheSlot for RecordingConfigSlot {
    fn has_redis(&self) -> bool {
        self.has_redis
    }

    fn as_target(&self) -> &dyn ConfigCacheTarget {
        self
    }
}

pub(crate) struct RecordingCaches {
    pub(crate) spend: Arc<RecordingTarget>,
    pub(crate) cli: Arc<RecordingTarget>,
    pub(crate) config: Arc<RecordingConfigSlot>,
    pub(crate) auth: Arc<RecordingTarget>,
}

impl RecordingCaches {
    pub(crate) fn new(has_redis: bool) -> Arc<Self> {
        Arc::new(Self {
            spend: Arc::new(RecordingTarget::default()),
            cli: Arc::new(RecordingTarget::default()),
            config: Arc::new(RecordingConfigSlot::new(has_redis)),
            auth: Arc::new(RecordingTarget::default()),
        })
    }

    pub(crate) fn targets(&self) -> CacheAttachTargets {
        CacheAttachTargets {
            spend_counter: Arc::<RecordingTarget>::clone(&self.spend),
            cli_sso: Arc::<RecordingTarget>::clone(&self.cli),
            config: Arc::<RecordingConfigSlot>::clone(&self.config),
            auth: Arc::<RecordingTarget>::clone(&self.auth),
        }
    }
}

pub(crate) struct NoopHooks;

impl ServiceHooks for NoopHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn StdError + Send + Sync)) {}
}

fn policy() -> PolicySettings {
    PolicySettings {
        enabled: true,
        failure_threshold: 3,
        recovery_timeout: Duration::from_secs(10),
        timeout_min_duration: Duration::from_secs(60),
        timeout_log_interval: Duration::from_secs(60),
    }
}

pub(crate) fn zero_clock() -> BreakerClock {
    Arc::new(|| Duration::ZERO)
}

pub(crate) fn wiring() -> RedisCacheWiring {
    RedisCacheWiring {
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(NoopHooks),
        policy: policy(),
        clock: zero_clock(),
        default_ttl: 120,
        default_major_version: 7,
    }
}

pub(crate) fn cache_clock() -> Clock {
    Arc::new(|| 0.0_f64)
}

pub(crate) fn dual_cache(redis: Option<Arc<RedisCache>>) -> DualCache<LocalMemoryOps> {
    let memory = LocalMemoryOps::new(1024, cache_clock()).expect("the local memory tier builds");
    DualCache::new(
        Arc::new(memory),
        redis,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    )
}

pub(crate) fn router_handle(with_router: bool) -> Arc<RouterHandle> {
    let router = with_router.then(|| {
        ProxyRouter::build(RouterParts {
            entries: Vec::new(),
            generated_ids: Vec::new(),
            settings: RouterSettings::default(),
            model_group_alias: IndexMap::new(),
            routing_groups: None,
            search_tools: Vec::new(),
            cache_responses: false,
            environment: BTreeMap::new(),
            construction: RouterConstruction::default(),
            timezones: TimeZoneDatabase::from_env(),
        })
        .expect("the empty router builds")
    });
    Arc::new(RouterHandle::new(router))
}

pub(crate) fn cache_params(source: &str) -> CacheParams {
    serde_json::from_str(source).expect("the cache params decode")
}

pub(crate) fn cache_runtime(
    usage: Option<Arc<RedisCache>>,
    caches: &RecordingCaches,
    variables: BTreeMap<String, String>,
    router: Arc<RouterHandle>,
    enable_redis_auth_cache: bool,
) -> CacheRuntime {
    let env = CacheRuntimeEnv {
        secrets: LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(variables.clone())),
        },
        environment: variables,
        wiring: Arc::new(wiring()),
        router,
        enable_redis_auth_cache,
        clock: cache_clock(),
    };
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let deps = env.semantic_deps(ProxiedClient::outbound(&Arc::new(policy)).unwrap(), None);
    CacheRuntime::new(usage, caches.targets(), env, deps)
}

pub(crate) fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub(crate) fn refused_port() -> RefusedPort {
    RefusedPort::bind().expect("a refused port")
}

// The stored row reaches RedisOverrides through the same split the cache settings take, not through serde_json's arbitrary-precision number form
pub(crate) fn overrides(port: u16) -> RedisOverrides {
    let text = format!(
        r#"{{"host": "127.0.0.1", "port": {port}, "socket_timeout": 1.0, "socket_connect_timeout": 1.0}}"#
    );
    redis_overrides(object(&text)).expect("the overrides are valid")
}

pub(crate) async fn standalone_cache() -> (Arc<RedisCache>, RefusedPort) {
    let refused = refused_port();
    let request = RedisCacheRequest {
        overrides: overrides(refused.address.port()),
        family: RedisCacheFamily::Standalone,
        namespace: None,
        redis_flush_size: None,
    };
    let cache = wiring()
        .build(request, &environment(&[]))
        .await
        .expect("the cache builds against a refused port");
    (Arc::new(cache), refused)
}

#[derive(Clone)]
pub(crate) struct LogLine {
    pub(crate) level: Level,
    pub(crate) message: String,
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

struct LogCapture(Arc<Mutex<Vec<LogLine>>>);

impl<S: Subscriber> Layer<S> for LogCapture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(LogLine {
                level: *event.metadata().level(),
                message: visitor.0,
            });
    }
}

pub(crate) fn capture_logs<F, T>(run: F) -> (T, Vec<LogLine>)
where
    F: FnOnce() -> T,
{
    let lines = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(LogCapture(Arc::clone(&lines)));
    let outcome = with_default(subscriber, run);
    let captured = lines.lock().unwrap_or_else(PoisonError::into_inner).clone();
    (outcome, captured)
}

pub(crate) async fn capture_async_logs<F, T>(run: F) -> (T, Vec<LogLine>)
where
    F: Future<Output = T>,
{
    let lines = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(LogCapture(Arc::clone(&lines)));
    let guard = set_default(subscriber);
    let outcome = run.await;
    drop(guard);
    let captured = lines.lock().unwrap_or_else(PoisonError::into_inner).clone();
    (outcome, captured)
}

#[derive(Parser)]
struct TestEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct AgentDatabase {
    fixture: PostgresFixture,
    pool: Pool,
}

impl AgentDatabase {
    pub(crate) async fn start() -> Self {
        let url = TestEnvironment::parse_from(["shared-port-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the catalogs are UTF-8");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a Postgres database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .expect("the fixture pool builds");
        Self { fixture, pool }
    }

    pub(crate) fn store(&self) -> PostgresStore {
        PostgresStore {
            pool: Some(self.pool.clone()),
        }
    }

    pub(crate) async fn run(&self, sql: &str) {
        let client = self.pool.get().await.expect("a fixture connection");
        client.batch_execute(sql).await.expect("the statements run");
    }

    pub(crate) async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

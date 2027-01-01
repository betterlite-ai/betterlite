use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as StdError;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_repository::credential::CredentialError;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::connect::{RedisCacheOptions, connect};
use betterlite_redis::redis_client_reuse::breaker::{BreakerAdmission, BreakerOpen};
use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::credentials::registry::CredentialRegistry;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::sleep;

use super::support::{cipher, json_value, lock, overlay_with_general};
use crate::cleanup_schedule::ports::{CacheMaxSize, CleanupScheduler};
use crate::config_boot::test_support::{LogBuffer, secret_lookup};
use crate::db_config_overlay::error::EndpointInstallError;
use crate::db_config_overlay::pass_through::PassThroughInstaller;
use crate::db_config_overlay::state::OverlayState;
use crate::db_object_sync::search_tools::config::ConfigSearchTool;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists,
};
use crate::deployment_sync::ports::{
    CleanupSchedulerSlot, ConfigParamError, ConfigParams, CredentialRows, DeploymentRouter,
    DeploymentSyncPorts, GeneralSettingsEffects, LiveCleanupScheduler, ModelRows, NonLlmSync,
    ReconcileData, RouterBuild, UiSettingsSync,
};
use crate::job_scheduler::{BoxFuture, JobFn, JobSpec, SchedulerError, SchedulerState};

#[derive(Clone, Default)]
pub(crate) struct Journal(Arc<Mutex<Vec<String>>>);

impl Journal {
    pub(crate) fn push(&self, entry: &str) {
        lock(&self.0).push(entry.to_owned());
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        lock(&self.0).clone()
    }
}

fn entry(prefix: &str, has_database: bool) -> String {
    if has_database {
        format!("{prefix}:db")
    } else {
        format!("{prefix}:no-db")
    }
}

struct RecordingUi {
    journal: Journal,
}

#[async_trait]
impl UiSettingsSync for RecordingUi {
    async fn sync_ui_settings(&self, db: Option<PrismaClient<'_>>, _state: &mut OverlayState) {
        self.journal.push(&entry("ui", db.is_some()));
    }
}

struct RecordingRows {
    journal: Journal,
}

#[async_trait]
impl ModelRows for RecordingRows {
    async fn read_model_rows(&self, db: Option<PrismaClient<'_>>) -> Option<Vec<ProxyModelTable>> {
        self.journal.push(&entry("rows", db.is_some()));
        Some(Vec::new())
    }
}

struct RecordingCredentials {
    journal: Journal,
}

#[async_trait]
impl CredentialRows for RecordingCredentials {
    async fn read_credentials(
        &self,
        db: Option<PrismaClient<'_>>,
    ) -> Result<Vec<JsonData>, CredentialError> {
        self.journal.push(&entry("credentials", db.is_some()));
        Ok(Vec::new())
    }
}

struct RecordingObjects {
    journal: Journal,
}

#[async_trait]
impl NonLlmSync for RecordingObjects {
    async fn sync_non_llm_objects(&self) {
        self.journal.push("objects");
    }
}

struct NoopParams;

#[async_trait]
impl ConfigParams for NoopParams {
    async fn prefetch(&self, _names: &[&str]) {}

    async fn read(&self, _name: &str) -> Result<Option<JsonValue>, ConfigParamError> {
        Ok(None)
    }
}

struct EmptyConfig;

#[async_trait]
impl ConfigOverlayPort for EmptyConfig {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        Ok(ConfigWithBaseline::from_values(BTreeMap::new()))
    }

    async fn serve_pass_through_endpoints(
        &self,
        _endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}

struct NoopRouter;

#[async_trait]
impl DeploymentRouter for NoopRouter {
    fn exists(&self) -> bool {
        false
    }

    fn model_ids(&self) -> BTreeSet<String> {
        BTreeSet::new()
    }

    fn db_model(&self, _id: &str) -> Option<bool> {
        None
    }

    async fn build(&self, _build: RouterBuild) {}

    fn set_search_tools(&self, _tools: Vec<ConfigSearchTool>) {}

    fn upsert_deployment(&self, _deployment: JsonObject) -> bool {
        false
    }

    fn delete_deployment(&self, _id: &str) {}

    fn with_settings_target(
        &self,
        _apply: &mut dyn FnMut(&mut dyn RouterSettingsTarget) -> Result<(), RouterSettingsError>,
    ) -> Result<(), RouterSettingsError> {
        Ok(())
    }
}

struct NoCallbacks;

impl CallbackLists for NoCallbacks {
    fn entries(&self) -> Vec<(CallbackList, CallbackEntry)> {
        Vec::new()
    }

    fn add_name(&self, _list: CallbackList, _name: &str) {}

    fn add_custom_logger(&self, _name: &str, _event: CallbackEvent) {}

    fn remove_entry(&self, _list: CallbackList, _entry: &CallbackEntry) {}

    fn restore_entry(&self, _list: CallbackList, _entry: &CallbackEntry) {}
}

struct NoopInstaller;

#[async_trait]
impl PassThroughInstaller for NoopInstaller {
    async fn install(&self, _endpoints: &[JsonValue]) -> Result<(), EndpointInstallError> {
        Ok(())
    }
}

struct NoopCache;

impl CacheMaxSize for NoopCache {
    fn resize(&self, _max_size: Option<usize>) {}
}

struct NoopScheduler;

impl CleanupScheduler for NoopScheduler {
    fn scheduler_state(&self) -> SchedulerState {
        SchedulerState::Running
    }

    fn has_job(&self, _id: &str) -> bool {
        false
    }

    fn insert_job(&mut self, _spec: JobSpec) -> Result<(), SchedulerError> {
        Ok(())
    }

    fn remove_existing_job(&mut self, _id: &str) -> Result<(), SchedulerError> {
        Ok(())
    }
}

fn noop_job() -> JobFn {
    Arc::new(|| {
        let future: BoxFuture<'static, ()> = Box::pin(async {});
        future
    })
}

fn reconcile_data() -> ReconcileData {
    let installer: Arc<dyn PassThroughInstaller> = Arc::new(NoopInstaller);
    let cache: Arc<dyn CacheMaxSize + Send + Sync> = Arc::new(NoopCache);
    let scheduler: LiveCleanupScheduler = Arc::new(AsyncMutex::new(NoopScheduler));
    ReconcileData {
        cipher: Arc::new(cipher()),
        warnings: Arc::new(Warnings::default()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
        secrets: secret_lookup(None),
        installer,
        effects: GeneralSettingsEffects {
            scheduler: Arc::new(CleanupSchedulerSlot::from(scheduler)),
            cache,
            plugins: Arc::new(PluginRegistry::default()),
            stagger: StaggerSettings::default(),
            identity: String::from("b10290-test"),
            timezone: None,
            timezones: TimeZoneDatabase::from_env(),
            job: noop_job(),
        },
    }
}

pub(crate) struct SyncHarness {
    pub(crate) sync: Arc<DeploymentSync>,
    pub(crate) journal: Journal,
}

impl SyncHarness {
    pub(crate) fn new() -> Self {
        let journal = Journal::default();
        Self::with_parts(
            Arc::new(RecordingRows {
                journal: journal.clone(),
            }),
            overlay_with_general(&json_value("{}")),
            journal,
        )
    }

    pub(crate) fn with_rows(rows: Arc<dyn ModelRows>) -> Self {
        let overlay = overlay_with_general(&json_value("{}"));
        Self::with_rows_and_overlay(rows, overlay)
    }

    pub(crate) fn with_rows_and_overlay(rows: Arc<dyn ModelRows>, overlay: OverlayState) -> Self {
        Self::with_parts(rows, overlay, Journal::default())
    }

    fn with_parts(rows: Arc<dyn ModelRows>, overlay: OverlayState, journal: Journal) -> Self {
        let ports = DeploymentSyncPorts {
            overlay: Arc::new(AsyncMutex::new(overlay)),
            config: Arc::new(EmptyConfig),
            config_params: Arc::new(NoopParams),
            rows,
            ui_settings: Arc::new(RecordingUi {
                journal: journal.clone(),
            }),
            router: Arc::new(NoopRouter),
            credentials: Arc::new(RecordingCredentials {
                journal: journal.clone(),
            }),
            registry: Arc::new(CredentialRegistry::default()),
            objects: Arc::new(RecordingObjects {
                journal: journal.clone(),
            }),
            callbacks: Arc::new(NoCallbacks),
        };
        let sync = Arc::new(DeploymentSync::new(
            ports,
            reconcile_data(),
            false,
            ModelReconcileLock::default(),
        ));
        Self { sync, journal }
    }
}

struct NoHooks;

impl ServiceHooks for NoHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn StdError + Send + Sync)) {}
}

struct OpenGate;

impl BreakerGate for OpenGate {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(0_u64))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn StdError + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn StdError + Send + Sync)) {}
}

pub(crate) async fn dead_redis() -> Arc<RedisCache> {
    let overrides: RedisOverrides =
        serde_json::from_str(r#"{"host":"127.0.0.1","port":1}"#).expect("the dead redis settings");
    let options = RedisCacheOptions {
        overrides,
        family: RedisCacheFamily::Standalone,
        namespace: None,
        default_ttl: 60,
        redis_flush_size: None,
        default_major_version: 7,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(NoHooks),
        gate: Arc::new(OpenGate),
    };
    let env = BTreeMap::<String, String>::new();
    Arc::new(
        connect(options, &env)
            .await
            .expect("an unreachable redis still yields a cache"),
    )
}

pub(crate) fn local_memory() -> Arc<LocalMemoryOps> {
    Arc::new(LocalMemoryOps::new(1024, Arc::new(|| 0.0_f64)).expect("the local memory tier"))
}

pub(crate) fn auth_cache() -> AuthCache<DualCache<LocalMemoryOps>> {
    let settings = DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    gateway_cache(local_memory(), local_memory(), None, settings, 30.0_f64)
}

pub(crate) async fn wait_for_log(logs: &LogBuffer, needle: &str) {
    for _attempt in 0..1_000_u16 {
        if logs.contents().contains(needle) {
            return;
        }
        sleep(Duration::from_millis(5)).await;
    }
    panic!("log line did not arrive: {needle}");
}

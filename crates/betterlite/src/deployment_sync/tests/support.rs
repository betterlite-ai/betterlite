use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as StdError;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::credentials::{CredentialItem, CredentialValues};
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::Payload;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::credential::CredentialError;
use betterlite_db::resource_rows::model::{ModelFields, ProxyModelTable};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_models::decisions::Json;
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
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredValue};
use betterlite_server::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server::credentials::registry::CredentialRegistry;
use betterlite_server::db_row_decrypt::warnings::Warnings;
use betterlite_server::model_reconcile_lock::ModelReconcileLock;
use betterlite_server::plugin_routes::config::PluginRegistry;
use betterlite_server::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server::proxy_config_state::state::ProxyConfigState;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Notify;

use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::cleanup_schedule::ports::{CacheMaxSize, CleanupScheduler};
use crate::config_boot::raw_secret_manager::RawSecretManager;
use crate::config_boot::test_support::secret_lookup;
use crate::db_config_overlay::error::EndpointInstallError;
use crate::db_config_overlay::pass_through::PassThroughInstaller;
use crate::db_config_overlay::state::{OverlayState, RuntimeEffect, RuntimeSink};
use crate::db_object_sync::search_tools::config::ConfigSearchTool;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists,
};
use crate::deployment_sync::lock;
use crate::deployment_sync::ports::{
    ConfigParamError, ConfigParams, CredentialRows, DeploymentRouter, DeploymentSyncPorts,
    GeneralSettingsEffects, ModelRows, NonLlmSync, ReconcileData, RouterBuild, UiSettingsSync,
};
use crate::deployment_sync::subscribers::{StartedSubscriber, StopFuture, SubscriberStopError};
use crate::deployment_sync::{DeploymentSync, ReconcileOutcome};
use crate::job_scheduler::{BoxFuture, JobFn, JobSpec, SchedulerError, SchedulerState};

const KEY: &str = "b8381-test-key";

// one ordered log every fake writes to, so a test can read the order of the side effects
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

struct NoopRuntime;

impl RuntimeSink for NoopRuntime {
    fn apply(&self, _effect: RuntimeEffect) {}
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

// B8397's prefetch and get_config_param: the five names, then one stored row per read
pub(crate) struct ScriptedParams {
    journal: Journal,
    rows: Mutex<BTreeMap<String, JsonValue>>,
    prefetched: Mutex<Vec<String>>,
}

impl ScriptedParams {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            rows: Mutex::new(BTreeMap::new()),
            prefetched: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn set(&self, name: &str, value: JsonValue) {
        let _previous = lock(&self.rows).insert(name.to_owned(), value);
    }

    pub(crate) fn prefetched(&self) -> Vec<String> {
        lock(&self.prefetched).clone()
    }
}

#[async_trait]
impl ConfigParams for ScriptedParams {
    async fn prefetch(&self, names: &[&str]) {
        self.journal.push("prefetch");
        *lock(&self.prefetched) = names.iter().map(|name| (*name).to_owned()).collect();
    }

    async fn read(&self, name: &str) -> Result<Option<JsonValue>, ConfigParamError> {
        self.journal.push(&format!("read:{name}"));
        Ok(lock(&self.rows).get(name).cloned())
    }
}

// _get_models_from_db: Some(rows) for a read, None when the read failed
pub(crate) struct FixedRows {
    journal: Journal,
    rows: Mutex<Option<Vec<ProxyModelTable>>>,
}

impl FixedRows {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            rows: Mutex::new(Some(Vec::new())),
        }
    }

    pub(crate) fn set(&self, rows: Vec<ProxyModelTable>) {
        *lock(&self.rows) = Some(rows);
    }

    pub(crate) fn set_missing(&self) {
        *lock(&self.rows) = None;
    }
}

#[async_trait]
impl ModelRows for FixedRows {
    async fn read_model_rows(&self, _db: Option<PrismaClient<'_>>) -> Option<Vec<ProxyModelTable>> {
        self.journal.push("rows");
        lock(&self.rows).clone()
    }
}

pub(crate) struct FixedCredentials {
    journal: Journal,
    rows: Mutex<Vec<JsonData>>,
    failing: AtomicBool,
}

impl FixedCredentials {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            rows: Mutex::new(Vec::new()),
            failing: AtomicBool::new(false),
        }
    }

    pub(crate) fn set(&self, rows: Vec<JsonData>) {
        *lock(&self.rows) = rows;
    }

    pub(crate) fn set_failing(&self) {
        self.failing.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl CredentialRows for FixedCredentials {
    async fn read_credentials(
        &self,
        _db: Option<PrismaClient<'_>>,
    ) -> Result<Vec<JsonData>, CredentialError> {
        self.journal.push("credentials");
        if self.failing.load(Ordering::SeqCst) {
            return Err(CredentialError::Database(DbError::NoDbConnected));
        }
        Ok(lock(&self.rows).clone())
    }
}

// B8379's config reload: every call answers the same values unless the test names that call as failing
pub(crate) struct ScriptedConfig {
    journal: Journal,
    calls: AtomicUsize,
    failing: Mutex<BTreeSet<usize>>,
    values: Mutex<BTreeMap<String, JsonValue>>,
}

impl ScriptedConfig {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            calls: AtomicUsize::new(0),
            failing: Mutex::new(BTreeSet::new()),
            values: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn set_values(&self, values: BTreeMap<String, JsonValue>) {
        *lock(&self.values) = values;
    }

    // 1-based reload calls that answer an error; every other call succeeds
    pub(crate) fn fail_calls(&self, calls: &[usize]) {
        *lock(&self.failing) = calls.iter().copied().collect();
    }
}

#[async_trait]
impl ConfigOverlayPort for ScriptedConfig {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        self.journal.push("config");
        let call = self.calls.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        if lock(&self.failing).contains(&call) {
            return Err(ConfigOverlayPortError::Reload);
        }
        Ok(ConfigWithBaseline::from_values(lock(&self.values).clone()))
    }

    async fn serve_pass_through_endpoints(
        &self,
        _endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}

// sync_ui_settings_to_general_settings: the call that must land before the reconcile lock, optionally held open
pub(crate) struct GateUiSettings {
    journal: Journal,
    calls: AtomicUsize,
    hold: AtomicBool,
    started: Notify,
    release: Notify,
}

impl GateUiSettings {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            calls: AtomicUsize::new(0),
            hold: AtomicBool::new(false),
            started: Notify::new(),
            release: Notify::new(),
        }
    }

    pub(crate) fn hold(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }

    pub(crate) fn started(&self) -> &Notify {
        &self.started
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl UiSettingsSync for GateUiSettings {
    async fn sync_ui_settings(&self, _db: Option<PrismaClient<'_>>, _state: &mut OverlayState) {
        self.journal.push("ui");
        let _count = self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.hold.load(Ordering::SeqCst) {
            return;
        }
        self.started.notify_one();
        self.release.notified().await;
    }
}

pub(crate) struct RecordingObjects {
    journal: Journal,
}

impl RecordingObjects {
    fn new(journal: Journal) -> Self {
        Self { journal }
    }
}

#[async_trait]
impl NonLlmSync for RecordingObjects {
    async fn sync_non_llm_objects(&self) {
        self.journal.push("objects");
    }
}

// The live router as add_deployment changes it, recording every call and the deployment ids it ends up with
pub(crate) struct RecordingRouter {
    journal: Journal,
    exists: AtomicBool,
    ids: Mutex<BTreeSet<String>>,
    queued_ids: Mutex<Vec<BTreeSet<String>>>,
    db_models: Mutex<BTreeMap<String, bool>>,
    builds: Mutex<Vec<(usize, usize)>>,
    upserts: Mutex<Vec<JsonObject>>,
    fail_groups: AtomicBool,
}

impl RecordingRouter {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            exists: AtomicBool::new(false),
            ids: Mutex::new(BTreeSet::new()),
            queued_ids: Mutex::new(Vec::new()),
            db_models: Mutex::new(BTreeMap::new()),
            builds: Mutex::new(Vec::new()),
            upserts: Mutex::new(Vec::new()),
            fail_groups: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_exists(&self, exists: bool) {
        self.exists.store(exists, Ordering::SeqCst);
    }

    pub(crate) fn set_ids(&self, ids: &[&str]) {
        *lock(&self.ids) = ids.iter().map(|id| (*id).to_owned()).collect();
    }

    pub(crate) fn add_id(&self, id: &str) {
        let _inserted = lock(&self.ids).insert(id.to_owned());
    }

    pub(crate) fn queue_model_ids(&self, ids: &[&str]) {
        let queued: BTreeSet<String> = ids.iter().map(|id| (*id).to_owned()).collect();
        lock(&self.queued_ids).push(queued);
    }

    pub(crate) fn set_db_model(&self, id: &str, db_model: bool) {
        let _previous = lock(&self.db_models).insert(id.to_owned(), db_model);
    }

    pub(crate) fn fail_groups(&self) {
        self.fail_groups.store(true, Ordering::SeqCst);
    }

    pub(crate) fn builds(&self) -> Vec<(usize, usize)> {
        lock(&self.builds).clone()
    }

    pub(crate) fn ids(&self) -> BTreeSet<String> {
        lock(&self.ids).clone()
    }

    pub(crate) fn upserted_ids(&self) -> Vec<String> {
        lock(&self.upserts)
            .iter()
            .filter_map(deployment_id)
            .collect()
    }
}

impl DeploymentRouter for RecordingRouter {
    fn exists(&self) -> bool {
        self.exists.load(Ordering::SeqCst)
    }

    fn model_ids(&self) -> BTreeSet<String> {
        self.journal.push("model_ids");
        let queued = {
            let mut queue = lock(&self.queued_ids);
            if queue.is_empty() {
                None
            } else {
                Some(queue.remove(0))
            }
        };
        match queued {
            Some(ids) => {
                *lock(&self.ids) = ids.clone();
                ids
            }
            None => lock(&self.ids).clone(),
        }
    }

    fn db_model(&self, id: &str) -> Option<bool> {
        lock(&self.db_models).get(id).copied()
    }

    fn build(&self, build: RouterBuild) {
        self.journal.push("build");
        let ids: BTreeSet<String> = build.deployments.iter().filter_map(deployment_id).collect();
        let tools = build.search_tools.as_ref().map_or(0, |tools| tools.len());
        lock(&self.builds).push((build.deployments.len(), tools));
        for id in &ids {
            let _previous = lock(&self.db_models).insert(id.clone(), true);
        }
        *lock(&self.ids) = ids;
        self.exists.store(true, Ordering::SeqCst);
    }

    fn set_search_tools(&self, _tools: Vec<ConfigSearchTool>) {
        self.journal.push("search_tools");
    }

    fn upsert_deployment(&self, deployment: JsonObject) -> bool {
        let id = deployment_id(&deployment);
        let label = match &id {
            Some(id) => format!("upsert:{id}"),
            None => String::from("upsert"),
        };
        self.journal.push(&label);
        if let Some(found) = &id {
            let _inserted = lock(&self.ids).insert(found.clone());
            let _previous = lock(&self.db_models).insert(found.clone(), true);
        }
        lock(&self.upserts).push(deployment);
        true
    }

    fn delete_deployment(&self, id: &str) {
        self.journal.push(&format!("delete:{id}"));
        let _removed = lock(&self.ids).remove(id);
        let _model = lock(&self.db_models).remove(id);
    }

    fn with_settings_target(
        &self,
        apply: &mut dyn FnMut(&mut dyn RouterSettingsTarget) -> Result<(), RouterSettingsError>,
    ) -> Result<(), RouterSettingsError> {
        self.journal.push("settings");
        let mut target = RecordingTarget {
            journal: self.journal.clone(),
            fail_groups: self.fail_groups.load(Ordering::SeqCst),
        };
        apply(&mut target)
    }
}

pub(crate) struct RecordingTarget {
    journal: Journal,
    fail_groups: bool,
}

impl RouterSettingsTarget for RecordingTarget {
    fn set_optional_pre_call_checks(
        &mut self,
        _checks: &JsonValue,
    ) -> Result<(), RouterSettingsError> {
        self.journal.push("target:pre_call_checks");
        Ok(())
    }

    fn init_routing_strategy(
        &mut self,
        _strategy: &JsonValue,
        _args: &JsonValue,
    ) -> Result<(), RouterSettingsError> {
        self.journal.push("target:routing_strategy");
        Ok(())
    }

    fn apply_updated_strategy_args(&mut self) -> Result<(), RouterSettingsError> {
        self.journal.push("target:strategy_args");
        Ok(())
    }

    fn apply_lar1(&mut self, _args: Option<&JsonValue>) -> Result<(), RouterSettingsError> {
        self.journal.push("target:lar1");
        Ok(())
    }

    fn init_routing_groups(
        &mut self,
        _input: Option<&JsonValue>,
    ) -> Result<(), RouterSettingsError> {
        self.journal.push("target:routing_groups");
        if !self.fail_groups {
            return Ok(());
        }
        Err(RouterSettingsError::Target {
            name: String::from("init_routing_groups"),
            message: String::from("invalid routing groups"),
        })
    }
}

fn deployment_id(deployment: &JsonObject) -> Option<String> {
    match deployment.get("model_info") {
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            None
        }
        Some(Json::Object(info)) => match info.get("id") {
            None
            | Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => None,
            Some(Json::Text(id)) => Some(id.clone()),
        },
    }
}

// LiteLLM's module-level callback lists plus the logging_callback_manager edits the sync makes
#[derive(Default)]
pub(crate) struct MemoryCallbacks {
    lists: Mutex<BTreeMap<CallbackList, Vec<CallbackEntry>>>,
}

impl MemoryCallbacks {
    pub(crate) fn entries_of(&self, list: CallbackList) -> Vec<CallbackEntry> {
        lock(&self.lists).get(&list).cloned().unwrap_or_default()
    }

    pub(crate) fn seed(&self, list: CallbackList, entry: CallbackEntry) {
        lock(&self.lists).entry(list).or_default().push(entry);
    }
}

impl CallbackLists for MemoryCallbacks {
    fn entries(&self) -> Vec<(CallbackList, CallbackEntry)> {
        lock(&self.lists)
            .iter()
            .flat_map(|(list, entries)| {
                let list = *list;
                entries.iter().map(move |entry| (list, entry.clone()))
            })
            .collect()
    }

    fn add_name(&self, list: CallbackList, name: &str) {
        let mut lists = lock(&self.lists);
        let entries = lists.entry(list).or_default();
        let entry = CallbackEntry::Name(name.to_owned());
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }

    fn add_custom_logger(&self, name: &str, event: CallbackEvent) {
        let identity = CallbackIdentity {
            class_name: name.to_owned(),
            attributes: IndexMap::new(),
        };
        let mut lists = lock(&self.lists);
        for list in event_lists(event) {
            let entries = lists.entry(list).or_default();
            let displaced = CallbackEntry::Name(name.to_owned());
            entries.retain(|entry| *entry != displaced);
            let logger = CallbackEntry::Logger(identity.clone());
            if !entries.contains(&logger) {
                entries.push(logger);
            }
        }
    }

    fn remove_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        if let Some(entries) = lock(&self.lists).get_mut(&list) {
            entries.retain(|found| found != entry);
        }
    }

    fn restore_entry(&self, list: CallbackList, entry: &CallbackEntry) {
        let mut lists = lock(&self.lists);
        let entries = lists.entry(list).or_default();
        if !entries.contains(entry) {
            entries.push(entry.clone());
        }
    }
}

const fn event_lists(event: CallbackEvent) -> [CallbackList; 2] {
    match event {
        CallbackEvent::Success => [
            CallbackList::SuccessCallback,
            CallbackList::AsyncSuccessCallback,
        ],
        CallbackEvent::Failure => [
            CallbackList::FailureCallback,
            CallbackList::AsyncFailureCallback,
        ],
    }
}

pub(crate) fn logger_entry(name: &str) -> CallbackEntry {
    CallbackEntry::Logger(CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    })
}

pub(crate) struct FakeSubscriber {
    journal: Journal,
    failing: AtomicBool,
}

impl FakeSubscriber {
    pub(crate) fn new(journal: Journal) -> Self {
        Self {
            journal,
            failing: AtomicBool::new(false),
        }
    }

    pub(crate) fn failing(journal: Journal) -> Self {
        let subscriber = Self::new(journal);
        subscriber.failing.store(true, Ordering::SeqCst);
        subscriber
    }
}

impl StartedSubscriber for FakeSubscriber {
    fn stop(&self) -> StopFuture<'_> {
        Box::pin(async move {
            self.journal.push("stop");
            if !self.failing.load(Ordering::SeqCst) {
                return Ok(());
            }
            Err(SubscriberStopError {
                message: String::from("stop failed"),
            })
        })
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
    gateway_cache(local_memory(), local_memory(), None, settings, 30.0)
}

pub(crate) fn json_value(text: &str) -> JsonValue {
    serde_json::from_str::<JsonValue>(text).expect("the test JSON parses")
}

pub(crate) fn model_row(id: &str) -> ProxyModelTable {
    row_with(id, "gpt-3.5-turbo")
}

pub(crate) fn complexity_row(id: &str) -> ProxyModelTable {
    row_with(id, "auto_router/complexity_router")
}

fn row_with(id: &str, model: &str) -> ProxyModelTable {
    let mut params = BTreeMap::new();
    let _previous = params.insert("model".to_owned(), JsonData::String(model.to_owned()));
    ProxyModelTable {
        fields: ModelFields {
            model_id: id.to_owned(),
            model_name: String::from("gpt"),
            litellm_params: Payload(params),
            model_info: None,
            blocked: false,
            created_at: None,
            created_by: None,
            updated_at: None,
            updated_by: None,
        },
    }
}

pub(crate) fn stored_row(name: &str, values: BTreeMap<String, JsonData>) -> JsonData {
    let mut fields = BTreeMap::new();
    let _name = fields.insert(
        "credential_name".to_owned(),
        JsonData::String(name.to_owned()),
    );
    let _values = fields.insert("credential_values".to_owned(), JsonData::Object(values));
    let _info = fields.insert(
        "credential_info".to_owned(),
        JsonData::Object(BTreeMap::new()),
    );
    JsonData::Object(fields)
}

pub(crate) fn config_item(name: &str) -> CredentialItem {
    CredentialItem {
        credential_name: name.to_owned(),
        credential_info: Payload::default(),
        credential_values: CredentialValues::default(),
    }
}

pub(crate) fn generated_id(model_name: &str, params: &[(&str, &str)]) -> String {
    let mut object = JsonObject::new();
    for (key, value) in params {
        let _previous = object.insert((*key).to_owned(), Json::Text((*value).to_owned()));
    }
    generate_model_id(model_name, &object)
}

pub(crate) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(crate) fn sealed(text: &str) -> String {
    let stored = cipher()
        .encrypt_value(
            StoredValue::<()>::Text(SecretString::from(text.to_owned())),
            None,
        )
        .expect("the test value seals");
    let StoredValue::Text(sealed) = stored else {
        panic!("a text value seals as text");
    };
    sealed.expose_secret().to_owned()
}

fn overlay_state() -> OverlayState {
    let runtime: Arc<dyn RuntimeSink> = Arc::new(NoopRuntime);
    OverlayState {
        config: ProxyConfigState::new(PathBuf::from("/etc/betterlite/config.yaml"), false),
        secrets: RawSecretManager::new(secret_lookup(None)),
        runtime,
        startup_pass_through: Vec::new(),
        warned_shadowed: BTreeSet::new(),
        cleanup: CleanupScheduleState::default(),
    }
}

fn reconcile_data(environment: Arc<AsyncMutex<BTreeMap<String, String>>>) -> ReconcileData {
    let installer: Arc<dyn PassThroughInstaller> = Arc::new(NoopInstaller);
    let cache: Arc<dyn CacheMaxSize + Sync> = Arc::new(NoopCache);
    let scheduler: Box<dyn CleanupScheduler + Send> = Box::new(NoopScheduler);
    ReconcileData {
        cipher: Arc::new(cipher()),
        warnings: Arc::new(Warnings::default()),
        environment,
        secrets: secret_lookup(None),
        installer,
        effects: GeneralSettingsEffects {
            scheduler: Some(Arc::new(AsyncMutex::new(scheduler))),
            cache,
            plugins: Arc::new(PluginRegistry::default()),
            stagger: StaggerSettings::default(),
            identity: String::from("b8381-test"),
            timezone: None,
            timezones: TimeZoneDatabase::from_env(),
            job: noop_job(),
        },
    }
}

pub(crate) struct Fakes {
    pub(crate) params: Arc<ScriptedParams>,
    pub(crate) rows: Arc<FixedRows>,
    pub(crate) config: Arc<ScriptedConfig>,
    pub(crate) credentials: Arc<FixedCredentials>,
    pub(crate) router: Arc<RecordingRouter>,
    pub(crate) ui: Arc<GateUiSettings>,
    pub(crate) objects: Arc<RecordingObjects>,
    pub(crate) registry: Arc<CredentialRegistry>,
    pub(crate) callbacks: Arc<MemoryCallbacks>,
}

impl Fakes {
    fn new(journal: &Journal) -> Self {
        let router = Arc::new(RecordingRouter::new(journal.clone()));
        router.set_exists(true);
        Self {
            params: Arc::new(ScriptedParams::new(journal.clone())),
            rows: Arc::new(FixedRows::new(journal.clone())),
            config: Arc::new(ScriptedConfig::new(journal.clone())),
            credentials: Arc::new(FixedCredentials::new(journal.clone())),
            router,
            ui: Arc::new(GateUiSettings::new(journal.clone())),
            objects: Arc::new(RecordingObjects::new(journal.clone())),
            registry: Arc::new(CredentialRegistry::default()),
            callbacks: Arc::new(MemoryCallbacks::default()),
        }
    }

    fn ports(&self, overlay: Arc<AsyncMutex<OverlayState>>) -> DeploymentSyncPorts {
        let config: Arc<dyn ConfigOverlayPort> = Arc::clone(&self.config);
        let params: Arc<dyn ConfigParams> = Arc::clone(&self.params);
        let rows: Arc<dyn ModelRows> = Arc::clone(&self.rows);
        let ui_settings: Arc<dyn UiSettingsSync> = Arc::clone(&self.ui);
        let router: Arc<dyn DeploymentRouter> = Arc::clone(&self.router);
        let credentials: Arc<dyn CredentialRows> = Arc::clone(&self.credentials);
        let objects: Arc<dyn NonLlmSync> = Arc::clone(&self.objects);
        let callbacks: Arc<dyn CallbackLists> = Arc::clone(&self.callbacks);
        DeploymentSyncPorts {
            overlay,
            config,
            config_params: params,
            rows,
            ui_settings,
            router,
            credentials,
            registry: Arc::clone(&self.registry),
            objects,
            callbacks,
        }
    }
}

pub(crate) struct Harness {
    pub(crate) sync: Arc<DeploymentSync>,
    pub(crate) journal: Journal,
    pub(crate) fakes: Fakes,
    pub(crate) state: Arc<AsyncMutex<OverlayState>>,
    pub(crate) environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub(crate) lock: ModelReconcileLock,
}

impl Harness {
    pub(crate) fn new() -> Self {
        Self::build(false)
    }

    pub(crate) fn with_master_key() -> Self {
        Self::build(true)
    }

    fn build(master_key_set: bool) -> Self {
        let journal = Journal::default();
        let fakes = Fakes::new(&journal);
        let state = Arc::new(AsyncMutex::new(overlay_state()));
        let environment = Arc::new(AsyncMutex::new(BTreeMap::new()));
        let data = reconcile_data(Arc::clone(&environment));
        let ports = fakes.ports(Arc::clone(&state));
        let lock = ModelReconcileLock::default();
        let sync = Arc::new(DeploymentSync::new(
            ports,
            data,
            master_key_set,
            lock.clone(),
        ));
        Self {
            sync,
            journal,
            fakes,
            state,
            environment,
            lock,
        }
    }

    pub(crate) async fn add_deployment(&self) -> ReconcileOutcome {
        self.sync.add_deployment(None).await
    }

    pub(crate) async fn add_deployment_with_db(&self) -> ReconcileOutcome {
        let store = PostgresStore { pool: None };
        let availability = Availability::default();
        let client = PrismaClient {
            writer: &store,
            reader: &store,
            availability: &availability,
        };
        self.sync.add_deployment(Some(client)).await
    }

    pub(crate) async fn set_env(&self, name: &str, value: &str) {
        let _previous = self
            .environment
            .lock()
            .await
            .insert(name.to_owned(), value.to_owned());
    }

    pub(crate) async fn set_general(&self, name: &str, value: JsonValue) {
        let mut state = self.state.lock().await;
        let _inserted = state.config.general_settings.insert(name, value);
    }

    pub(crate) async fn general(&self, name: &str) -> Option<JsonValue> {
        self.state
            .lock()
            .await
            .config
            .general_settings
            .get(name)
            .cloned()
    }

    pub(crate) async fn store_model_in_db(&self) -> bool {
        self.state.lock().await.config.store_model_in_db
    }
}

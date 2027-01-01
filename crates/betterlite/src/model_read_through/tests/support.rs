use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::RouterSettings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::Payload;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::credential::CredentialError;
use betterlite_db::resource_rows::model::{ModelFields, ProxyModelTable};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredValue};
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::agents::ProxyDbObjects;
use betterlite_server::state::auth_request_policy::RunningSettings;
use betterlite_server_base::registry_read_through::RegistryReadThrough;
use betterlite_server_base::registry_read_through::resyncs::ModelResync;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::credentials::registry::CredentialRegistry;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::cleanup_schedule::ports::{CacheMaxSize, CleanupScheduler};
use crate::config_boot::raw_secret_manager::RawSecretManager;
use crate::config_boot::test_support::secret_lookup;
use crate::db_config_overlay::error::EndpointInstallError;
use crate::db_config_overlay::pass_through::PassThroughInstaller;
use crate::db_config_overlay::state::{OverlayState, RuntimeEffect, RuntimeSink};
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
use crate::model_read_through::{DeploymentModelSync, ModelsReadThrough};

const CIPHER_KEY: &str = "b9948-test-key";

const INSERT_MODEL_SQL: &str = "INSERT INTO \"LiteLLM_ProxyModelTable\" \
     (model_id, model_name, litellm_params, model_info, created_at, updated_at, created_by, \
     updated_by) \
     VALUES ($1, $2, $3::text::jsonb, $4::text::jsonb, '2026-01-02 03:04:05.123', \
     '2026-01-03 04:05:06.789', 'seed', 'seed')";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["model-read-through"])
        .url
        .map(SecretString::from)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// one ordered log every fake writes to, so a test reads the order of the side effects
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

// A provisioned database with the LiteLLM catalog tables, closed at the end of one test
pub(crate) struct Case {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Case {
    pub(crate) async fn new() -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let manager = Manager::new(config, NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    pub(crate) fn store(&self) -> Arc<PostgresStore> {
        Arc::clone(&self.store)
    }

    pub(crate) async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        // The closed pool's driver needs a turn to close its socket before DROP DATABASE.
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

pub(crate) async fn seed_model(store: &PostgresStore, id: &str, name: &str, params: &str) {
    let client = store.session().await.unwrap();
    let info: Option<&str> = None;
    let values: &[&(dyn ToSql + Sync)] = &[&id, &name, &params, &info];
    client.execute(INSERT_MODEL_SQL, values).await.unwrap();
}

pub(crate) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(CIPHER_KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

// a litellm_params value exactly as LiteLLM stores an encrypted one
pub(crate) fn sealed(text: &str) -> String {
    let stored = cipher()
        .encrypt_value(
            StoredValue::<()>::Text(SecretString::from(text.to_owned())),
            None,
        )
        .expect("the test value seals");
    let StoredValue::Text(value) = stored else {
        panic!("a text value seals as text");
    };
    value.expose_secret().to_owned()
}

pub(crate) fn model_row(id: &str) -> ProxyModelTable {
    let mut params = BTreeMap::new();
    let _previous = params.insert(
        "model".to_owned(),
        JsonData::String(String::from("gpt-4o-mini")),
    );
    ProxyModelTable {
        fields: ModelFields {
            model_id: id.to_owned(),
            model_name: String::from("gpt-test"),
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

// get_config_param reads nothing, so no general or router settings row is configured
struct EmptyParams;

#[async_trait]
impl ConfigParams for EmptyParams {
    async fn prefetch(&self, _names: &[&str]) {}

    async fn read(&self, _name: &str) -> Result<Option<JsonValue>, ConfigParamError> {
        Ok(None)
    }
}

// _get_models_from_db: the rows add_deployment rebuilds a router from
pub(crate) struct FixedRows {
    journal: Journal,
    rows: Mutex<Vec<ProxyModelTable>>,
}

impl FixedRows {
    fn new(journal: &Journal) -> Self {
        Self {
            journal: journal.clone(),
            rows: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn set(&self, rows: Vec<ProxyModelTable>) {
        *lock(&self.rows) = rows;
    }
}

#[async_trait]
impl ModelRows for FixedRows {
    async fn read_model_rows(&self, db: Option<PrismaClient<'_>>) -> Option<Vec<ProxyModelTable>> {
        db?;
        self.journal.push("rows");
        Some(lock(&self.rows).clone())
    }
}

// get_credentials, whose first read a test can hold open to see who waits on the reconcile lock
pub(crate) struct GateCredentials {
    journal: Journal,
    calls: AtomicUsize,
    gate: CredentialGate,
}

#[derive(Default)]
struct CredentialGate {
    hold_first: AtomicBool,
    started: Notify,
    release: Notify,
}

impl GateCredentials {
    fn new(journal: &Journal) -> Self {
        Self {
            journal: journal.clone(),
            calls: AtomicUsize::new(0),
            gate: CredentialGate::default(),
        }
    }

    pub(crate) fn hold_first(&self) {
        self.gate.hold_first.store(true, Ordering::SeqCst);
    }

    pub(crate) fn started(&self) -> &Notify {
        &self.gate.started
    }

    pub(crate) fn release(&self) {
        self.gate.release.notify_one();
    }
}

#[async_trait]
impl CredentialRows for GateCredentials {
    async fn read_credentials(
        &self,
        db: Option<PrismaClient<'_>>,
    ) -> Result<Vec<JsonData>, CredentialError> {
        if db.is_none() {
            return Err(CredentialError::Database(DbError::NoDbConnected));
        }
        self.journal.push("credentials:start");
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 && self.gate.hold_first.load(Ordering::SeqCst) {
            self.gate.started.notify_one();
            self.gate.release.notified().await;
        }
        self.journal.push("credentials:end");
        Ok(Vec::new())
    }
}

// B8379's config reload, answering an empty config every time
struct EmptyConfig {
    journal: Journal,
}

#[async_trait]
impl ConfigOverlayPort for EmptyConfig {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        self.journal.push("config");
        Ok(ConfigWithBaseline::from_values(BTreeMap::new()))
    }

    async fn serve_pass_through_endpoints(
        &self,
        _endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}

struct NoopUi;

#[async_trait]
impl UiSettingsSync for NoopUi {
    async fn sync_ui_settings(&self, _db: Option<PrismaClient<'_>>, _state: &mut OverlayState) {}
}

struct NoopObjects;

#[async_trait]
impl NonLlmSync for NoopObjects {
    async fn sync_non_llm_objects(&self) {}
}

// The live llm_router as add_deployment changes it: the absent flag, the builds, and each upserted deployment
pub(crate) struct RecordingRouter {
    journal: Journal,
    handle: Arc<RouterHandle>,
    state: RouterState,
}

#[derive(Default)]
struct RouterState {
    absent: AtomicBool,
    install_build: AtomicBool,
    builds: AtomicUsize,
    upserts: Mutex<Vec<JsonObject>>,
}

impl RecordingRouter {
    fn new(journal: &Journal, handle: &Arc<RouterHandle>) -> Self {
        Self {
            journal: journal.clone(),
            handle: Arc::clone(handle),
            state: RouterState::default(),
        }
    }

    pub(crate) fn set_exists(&self, exists: bool) {
        self.state.absent.store(!exists, Ordering::SeqCst);
    }

    // a build installs a real empty router in the handle, as RouterHandle::install does at startup
    pub(crate) fn install_build(&self) {
        self.state.install_build.store(true, Ordering::SeqCst);
    }

    pub(crate) fn builds(&self) -> usize {
        self.state.builds.load(Ordering::SeqCst)
    }

    pub(crate) fn upserts(&self) -> Vec<JsonObject> {
        lock(&self.state.upserts).clone()
    }

    pub(crate) fn upserted_ids(&self) -> Vec<String> {
        lock(&self.state.upserts)
            .iter()
            .filter_map(deployment_id)
            .collect()
    }
}

#[async_trait]
impl DeploymentRouter for RecordingRouter {
    fn exists(&self) -> bool {
        !self.state.absent.load(Ordering::SeqCst)
    }

    fn model_ids(&self) -> BTreeSet<String> {
        self.journal.push("model_ids");
        BTreeSet::new()
    }

    fn db_model(&self, _id: &str) -> Option<bool> {
        None
    }

    async fn build(&self, build: RouterBuild) {
        self.journal.push("build");
        let _count = self.state.builds.fetch_add(1, Ordering::SeqCst);
        for deployment in &build.deployments {
            if let Some(id) = deployment_id(deployment) {
                self.journal.push(&format!("built:{id}"));
            }
        }
        if self.state.install_build.load(Ordering::SeqCst) {
            let _installed = self.handle.install(empty_router());
        }
    }

    fn set_search_tools(&self, _tools: Vec<ConfigSearchTool>) {
        self.journal.push("search_tools");
    }

    fn upsert_deployment(&self, deployment: JsonObject) -> bool {
        let id = deployment_id(&deployment);
        let label = id
            .as_ref()
            .map_or_else(|| String::from("upsert"), |found| format!("upsert:{found}"));
        self.journal.push(&label);
        lock(&self.state.upserts).push(deployment);
        true
    }

    fn delete_deployment(&self, id: &str) {
        self.journal.push(&format!("delete:{id}"));
    }

    fn with_settings_target(
        &self,
        _apply: &mut dyn FnMut(&mut dyn RouterSettingsTarget) -> Result<(), RouterSettingsError>,
    ) -> Result<(), RouterSettingsError> {
        Ok(())
    }
}

fn empty_router() -> ProxyRouter {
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
    .expect("an empty router builds")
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

fn overlay_state() -> OverlayState {
    let runtime: Arc<dyn RuntimeSink> = Arc::new(NoopRuntime);
    let config = ProxyConfigState::new(PathBuf::from("/etc/betterlite/config.yaml"), true);
    OverlayState {
        policy: Arc::new(RunningSettings::from(&config)),
        config: Arc::new(AsyncMutex::new(config)),
        secrets: RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None))),
        runtime,
        startup_pass_through: Vec::new(),
        warned_shadowed: BTreeSet::new(),
        cleanup: CleanupScheduleState::default(),
    }
}

fn reconcile_data(environment: Arc<AsyncMutex<BTreeMap<String, String>>>) -> ReconcileData {
    let installer: Arc<dyn PassThroughInstaller> = Arc::new(NoopInstaller);
    let cache: Arc<dyn CacheMaxSize + Send + Sync> = Arc::new(NoopCache);
    let scheduler: LiveCleanupScheduler = Arc::new(AsyncMutex::new(NoopScheduler));
    ReconcileData {
        cipher: Arc::new(cipher()),
        warnings: Arc::new(Warnings::default()),
        environment,
        secrets: secret_lookup(None),
        installer,
        effects: GeneralSettingsEffects {
            scheduler: Arc::new(CleanupSchedulerSlot::from(scheduler)),
            cache,
            plugins: Arc::new(PluginRegistry::default()),
            stagger: StaggerSettings::default(),
            identity: String::from("b9948-test"),
            timezone: None,
            timezones: TimeZoneDatabase::from_env(),
            job: noop_job(),
        },
    }
}

pub(crate) struct Fakes {
    journal: Journal,
    pub(crate) rows: Arc<FixedRows>,
    pub(crate) credentials: Arc<GateCredentials>,
    pub(crate) router: Arc<RecordingRouter>,
}

impl Fakes {
    fn new(journal: &Journal, handle: &Arc<RouterHandle>) -> Self {
        Self {
            journal: journal.clone(),
            rows: Arc::new(FixedRows::new(journal)),
            credentials: Arc::new(GateCredentials::new(journal)),
            router: Arc::new(RecordingRouter::new(journal, handle)),
        }
    }

    fn ports(&self, overlay: Arc<AsyncMutex<OverlayState>>) -> DeploymentSyncPorts {
        let rows: Arc<dyn ModelRows> = Arc::<FixedRows>::clone(&self.rows);
        let router: Arc<dyn DeploymentRouter> = Arc::<RecordingRouter>::clone(&self.router);
        let credentials: Arc<dyn CredentialRows> = Arc::<GateCredentials>::clone(&self.credentials);
        DeploymentSyncPorts {
            overlay,
            config: Arc::new(EmptyConfig {
                journal: self.journal.clone(),
            }),
            config_params: Arc::new(EmptyParams),
            rows,
            ui_settings: Arc::new(NoopUi),
            router,
            credentials,
            registry: Arc::new(CredentialRegistry::default()),
            objects: Arc::new(NoopObjects),
            callbacks: Arc::new(NoCallbacks),
        }
    }
}

// B8381's DeploymentSync over the fakes, with the one reconcile lock and the router handle a read-through shares
pub(crate) struct Harness {
    sync: Arc<DeploymentSync>,
    pub(crate) journal: Journal,
    pub(crate) fakes: Fakes,
    lock: ModelReconcileLock,
    pub(crate) handle: Arc<RouterHandle>,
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
        let handle = Arc::new(RouterHandle::default());
        let fakes = Fakes::new(&journal, &handle);
        let state = Arc::new(AsyncMutex::new(overlay_state()));
        let environment = Arc::new(AsyncMutex::new(BTreeMap::new()));
        let ports = fakes.ports(Arc::clone(&state));
        let lock = ModelReconcileLock::default();
        let data = reconcile_data(environment);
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
            lock,
            handle,
        }
    }

    // a proxy that booted with a router, so the resync takes the add_rows_to_router branch
    pub(crate) fn install_router(&self) {
        let _installed = self.handle.install(empty_router());
    }

    pub(crate) fn model_sync(&self, store: &Arc<PostgresStore>) -> DeploymentModelSync {
        DeploymentModelSync {
            stores: RoutedStores::writer_only(Arc::clone(store)),
            router: Arc::clone(&self.handle),
            sync: Arc::clone(&self.sync),
            lock: self.lock.clone(),
        }
    }

    pub(crate) fn read_through(
        &self,
        store: &Arc<PostgresStore>,
        db: ProxyDbObjects,
    ) -> ModelsReadThrough {
        RegistryReadThrough::new(ModelResync {
            sync: self.model_sync(store),
            db,
        })
    }

    // B8612's ProxyDbObjects over a config with store_model_in_db set the given way
    pub(crate) fn db_objects(store_model_in_db: bool) -> ProxyDbObjects {
        ProxyDbObjects {
            config: Arc::new(ProxyConfigState::new(
                PathBuf::from("/etc/betterlite/config.yaml"),
                store_model_in_db,
            )),
            has_client: true,
        }
    }
}

#![cfg(test)]

mod database_ui;
mod live_settings;

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_pubsub::channel::INVALIDATION_CHANNEL;
use betterlite_auth::auth_pubsub::message::{Invalidation, encode};
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock as CacheClock;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_config::sections::auth_cache::Settings as AuthCacheSettings;
use betterlite_config::sections::config_param_cache::Settings as ParamCacheSettings;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::key_management_settings::Settings as KeyManagementSettings;
use betterlite_config::sections::prometheus_budget_refresh::Settings as PrometheusBudgetSettings;
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::types::GeneralSettings;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::api::anthropic_beta_config::matrix::BetaMatrix;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::gateway_request_tracking::SystemClock as RequestClock;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_spend::TokioPause;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::tool_policy::{RequestToolNames, ToolPolicyLookup};
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::capture_rate::settings::SpendCaptureRateCheckSettings;
use betterlite_models::decisions::Json;
use betterlite_models::fetch_policy::outcome::Unavailable;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_models::reload::ReloadOutcome;
use betterlite_models::source::CatalogProvenance;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings};
use betterlite_server::proxy_logging::state::{ProxyLogging, ProxyLoggingUpdate, values};
use betterlite_server::proxy_logging::testing::proxy_logging as test_proxy_logging;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::state::shared::StrategiesSlot;
use betterlite_server_management::jobs::ptu::PtuRollupRegistration;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::cache_settings_update::manager::{
    CacheParams, CacheReinit, CacheReinitError, CacheSettingsManager,
};
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_server_ops::config_param_cache::{CONFIG_CACHE_PREFIX, MISS_MARKER};
use betterlite_server_ops::credentials::registry::CredentialRegistry;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort as _;
use betterlite_server_ops::periodic_reloads::sources::{
    BetaHeadersSource, BetaMatrixFuture, CostMapFuture, ModelCostMapSource, ReloadSources,
};
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use betterlite_server_ops::server_registries::PassThroughState;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use betterlite_server_passthrough::pass_through_credentials::ProviderResolver;
use betterlite_vertex::credential_sources::sdk::{CredentialClock, SystemClock as VertexClock};
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot as VertexCredentialSnapshot;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use secrecy::SecretString;
use tempfile::TempDir;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use super::deployment::{
    DeploymentInputs, JobSettings, build_deployment_sync, reconcile_data, sync_ports,
};
use super::jobs::{JobParts, JobShared, job_inputs, live_general_settings};
use super::object_store::{
    DatabaseObjectStore, ReloadInputs, StoreInputs, object_store, settings_reloads,
};
use super::object_sync::{ObjectSyncInputs, build_object_sync};
use super::overlay::{OverlayBuild, OverlayInputs, build_overlay};
use super::port::SyncPortAdapter;
use super::read_through::{ReadThroughInputs, build_read_through};
use super::values::{SyncValues, config_params, sync_values};
use crate::background_jobs::adapters::spend_flush::tests::support::redis_cache;
use crate::background_jobs::inputs::{BackgroundJobHandles, LockedJobFactory, PrometheusBudget};
use crate::background_jobs::ports::{
    CaptureRateJobs, ExportJob, GatewayFlush, PtuRollupJobs, SpendExportKind, SpendExportSetup,
    SpendExports, SpendLockManager, VantageSetup, WorkerHeartbeat,
};
use crate::boot_registries::test_support::{loaded_config, mcp_registry};
use crate::cleanup_schedule::ports::CacheMaxSize;
use crate::config_boot::test_support::capture_logs;
use crate::db_config_overlay::pass_through::PassThroughInstaller;
use crate::db_config_overlay::route_installer::RouteInstaller;
use crate::db_config_overlay::runtime_sink::redaction::AlertRedactor;
use crate::db_config_overlay::runtime_sink::{LiveRuntimeSink, ProxyLoggingFailureSink};
use crate::db_config_overlay::source::ConfigSource;
use crate::db_config_overlay::state::OverlayState;
use crate::db_object_sync::DbObjectSync;
use crate::db_object_sync::object_rows::DatabaseObjectRows;
use crate::db_object_sync::ports::DbObjectStore as _;
use crate::db_object_sync::prompts::Prompts;
use crate::db_object_sync::settings_reloads::secret_manager::SelectingSecretManager;
use crate::db_object_sync::settings_reloads::semantic_filter::SemanticFilterSlotReload;
use crate::db_object_sync::settings_reloads::websearch::WebsearchCallbacks;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::config_params::CachedConfigParams;
use crate::deployment_sync::ports::{ConfigParams, DatabaseHandle};
use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::{BoxFuture, JobFn, SystemClock as JobSystemClock};
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::router_boot::tests::support::test_client;

const CONFIG_FILE: &str = "config.yaml";
const RELOADED_CONFIG: &str = "general_settings:\n  disable_spend_logs: true\n";
const RELOADED_KEY: &str = "disable_spend_logs";
const STARTUP_CONFIG: &str = r#"{"general_settings":{"pass_through_endpoints":[{"id":"syncwiring","path":"/sync-wiring","target":"https://sync-wiring.example"}]}}"#;
const ROUTE_TARGET: &str = "https://sync-wiring.example";
const EVICTED_PARAM: &str = "router_settings";
const ENV_NAME: &str = "SYNC_WIRING_MARKER";
const IDENTITY: &str = "sync-wiring-pod";
const TIMEZONE: &str = "UTC";

struct NoCredentials;

impl CredentialExecutor for NoCredentials {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        _project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(async { Err(CredentialCacheError::MissingCredentials) })
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow VertexCredentialSnapshot,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VertexCredentialSnapshot, CredentialCacheError>>
                + Send
                + 'borrow,
        >,
    > {
        Box::pin(async {
            Ok(VertexCredentialSnapshot {
                token: None,
                state: None,
                expires_at: None,
                expired: None,
                valid: None,
                quota_project_id: None,
                project_id: None,
            })
        })
    }
}

fn no_provider(_model: &str, _provider: Option<&str>) -> Option<String> {
    None
}

// Every outside port these tests never reach: no reload finds a database and no job runs
struct Idle;

impl ModelCostMapSource for Idle {
    fn refetch_cost_map(&self) -> CostMapFuture<'_> {
        Box::pin(async {
            ReloadOutcome::Unavailable(Unavailable {
                reason: "the wiring tests never fetch the cost map".to_owned(),
            })
        })
    }
}

impl BetaHeadersSource for Idle {
    fn reload(&self) -> BetaMatrixFuture<'_> {
        Box::pin(async { Arc::new(BetaMatrix(IndexMap::new())) })
    }
}

impl CacheReinit for Idle {
    fn init_cache(&self, _params: &CacheParams) -> Result<(), CacheReinitError> {
        Ok(())
    }

    fn switch_on_response_caching(&self) {}
}

impl PromptCallbackManager for Idle {
    fn add_litellm_callback(&mut self, _callback: &PromptManagementClient) {}

    fn remove_callback_from_all_lists(&mut self, _callback: &PromptManagementClient) {}
}

impl ToolPolicyLookup for Idle {
    fn is_initialized(&self) -> bool {
        false
    }

    fn effective_policies(
        &self,
        _tool_names: &[String],
        _key_permission_id: Option<&str>,
        _team_permission_id: Option<&str>,
    ) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    fn output_policy(&self, _tool_name: &str) -> String {
        String::new()
    }
}

impl RequestToolNames for Idle {
    fn names(&self, _route: &str, _request_data: &BTreeMap<String, GuardrailValue>) -> Vec<String> {
        Vec::new()
    }
}

#[async_trait]
impl WorkerHeartbeat for Idle {
    async fn beat(&self) {}

    async fn deregister(&self) {}
}

#[async_trait]
impl PtuRollupJobs for Idle {
    async fn registration(&self) -> Option<PtuRollupRegistration> {
        None
    }
}

#[async_trait]
impl CaptureRateJobs for Idle {
    async fn run(
        &self,
        _settings: Option<SpendCaptureRateCheckSettings>,
        _lock: Arc<dyn SpendLockManager>,
    ) {
    }
}

#[async_trait]
impl SpendExports for Idle {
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

#[async_trait]
impl SpendLockManager for Idle {
    async fn acquire_lock(
        &self,
        _cronjob_id: &str,
        _ttl: Option<i64>,
        _allow_reentrant: bool,
    ) -> Option<bool> {
        None
    }

    async fn release_lock(&self, _cronjob_id: &str) {}
}

struct Base {
    directory: TempDir,
    tasks: TaskTracker,
    values: SyncValues,
    environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    secrets: SecretLookup,
    python_hooks: Arc<PythonHooks>,
    logging: Arc<ProxyLogging>,
    pass_through: Arc<PassThroughState>,
    lookups: SelfHostedLookups,
}

struct Registries {
    router: Arc<RouterHandle>,
    strategies: StrategiesSlot,
    mcp: Arc<McpRegistry>,
    callbacks: Arc<RwLock<CallbackRegistry>>,
    credentials: Arc<CredentialRegistry>,
    auth_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    plugins: Arc<PluginRegistry>,
    jobs: JobSettings,
    cleanup_job: JobFn,
}

struct World {
    base: Base,
    overlay: OverlayBuild,
    database: DatabaseHandle,
    config_params: Arc<CachedConfigParams>,
    object_sync: Arc<DbObjectSync>,
    lock: ModelReconcileLock,
    registries: Registries,
}

impl World {
    fn deployment(&self) -> DeploymentInputs<'_> {
        DeploymentInputs {
            values: &self.base.values,
            overlay: &self.overlay,
            environment: &self.base.environment,
            secrets: &self.base.secrets,
            config_params: &self.config_params,
            object_sync: &self.object_sync,
            router: &self.registries.router,
            strategies: &self.registries.strategies,
            tasks: &self.base.tasks,
            lookups: &self.base.lookups,
            callbacks: &self.registries.callbacks,
            credentials: &self.registries.credentials,
            auth_cache: &self.registries.auth_cache,
            plugins: &self.registries.plugins,
            jobs: &self.registries.jobs,
            cleanup_job: &self.registries.cleanup_job,
            master_key_set: false,
            reconcile_lock: &self.lock,
        }
    }

    fn job_shared<'world>(&'world self, sync: &'world Arc<DeploymentSync>) -> JobShared<'world> {
        JobShared {
            values: &self.base.values,
            database: &self.database,
            deployment_sync: sync,
            object_sync: &self.object_sync,
            overlay: &self.overlay.state,
            environment: &self.base.environment,
            config_params: &self.config_params,
            router: &self.registries.router,
            secrets: &self.base.secrets,
            redis: None,
            auth_cache: &self.registries.auth_cache,
            jobs: &self.registries.jobs,
        }
    }

    fn store(&self) -> DatabaseObjectStore {
        object_store(StoreInputs {
            mcp: Arc::clone(&self.registries.mcp),
            values: &self.base.values,
            database: &self.database,
            overlay: &self.overlay.state,
            environment: &self.base.environment,
            pass_through: &self.base.pass_through,
            config_params: &self.config_params,
            rows: object_rows(&self.database),
            reloads: reload_inputs(&self.base),
        })
    }
}

fn pass_through_state() -> Arc<PassThroughState> {
    let secrets = LiveSecrets {
        environment: Arc::new(AsyncMutex::new(BTreeMap::<String, String>::new())),
        lookup: Arc::new(SecretLookup::environment_only()),
    };
    let clock: Arc<dyn CredentialClock> = Arc::new(VertexClock);
    let executor: Arc<dyn CredentialExecutor> = Arc::new(NoCredentials);
    let resolver: ProviderResolver = Arc::new(no_provider);
    Arc::new(PassThroughState::new(
        clock,
        executor,
        resolver,
        CredentialSnapshot::default(),
        secrets,
    ))
}

fn base() -> Base {
    let directory = TempDir::new().unwrap();
    fs::write(directory.path().join(CONFIG_FILE), RELOADED_CONFIG).unwrap();
    let general = GeneralSettings {
        cipher: CipherSettings {
            signing_key: Some(SecretString::from(IDENTITY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        master_key: None,
    };
    let clock: CacheClock = Arc::new(|| 1_000.0_f64);
    let param_cache = ParamCacheSettings {
        ttl_seconds: 60.0_f64,
    };
    let environment = BTreeMap::from([(ENV_NAME.to_owned(), IDENTITY.to_owned())]);
    Base {
        directory,
        tasks: TaskTracker::new(),
        values: sync_values(&general, param_cache, clock).unwrap(),
        environment: Arc::new(AsyncMutex::new(environment)),
        secrets: SecretLookup::environment_only(),
        python_hooks: Arc::new(PythonHooks::new(None)),
        logging: test_proxy_logging().unwrap().logging,
        pass_through: pass_through_state(),
        lookups: SelfHostedLookups {
            client: test_client(),
            credentials: SelfHostedCredentials::default(),
        },
    }
}

fn overlay_over(base: &Base) -> OverlayBuild {
    let file_config: ConfigMap = serde_json::from_str(STARTUP_CONFIG).unwrap();
    let source = ConfigSource {
        config_file_path: Some(base.directory.path().join(CONFIG_FILE)),
        bucket_reader: None,
    };
    let sink = LiveRuntimeSink {
        logging: Arc::clone(&base.logging),
        overrides: Arc::new(RuntimeOverrides::default()),
    };
    build_overlay(OverlayInputs {
        values: &base.values,
        file_config: &file_config,
        source,
        store_model_in_db: false,
        secrets: &base.secrets,
        python_hooks: &base.python_hooks,
        sink,
        environment: &base.environment,
        pass_through: &base.pass_through,
        rows: None,
    })
    .unwrap()
}

fn registries() -> Registries {
    let auth = GatewayAuthCache::build(&AuthCacheSettings::default()).unwrap();
    let cleanup_job: JobFn = Arc::new(|| -> BoxFuture<'static, ()> { Box::pin(async {}) });
    Registries {
        router: Arc::new(RouterHandle::default()),
        strategies: Arc::default(),
        mcp: mcp_registry(&loaded_config("{}")),
        callbacks: Arc::new(RwLock::new(CallbackRegistry::new(8_usize))),
        credentials: Arc::new(CredentialRegistry::default()),
        auth_cache: Arc::new(auth.cache),
        plugins: Arc::new(PluginRegistry::default()),
        jobs: JobSettings {
            stagger: StaggerSettings::default(),
            identity: IDENTITY.to_owned(),
            timezone: Some(TIMEZONE.to_owned()),
            timezones: TimeZoneDatabase::none(),
        },
        cleanup_job,
    }
}

// build_overlay starts the overlay worker, so every caller runs inside a tokio test
fn world() -> World {
    let base = base();
    let overlay = overlay_over(&base);
    let lock = ModelReconcileLock::default();
    let callbacks: Arc<AsyncMutex<dyn PromptCallbackManager + Send>> =
        Arc::new(AsyncMutex::new(Idle));
    let object_sync = build_object_sync(ObjectSyncInputs {
        overlay: &overlay.state,
        environment: &base.environment,
        agents: &Arc::new(AgentRegistry::default()),
        vector_stores: &Arc::default(),
        prompts: Prompts {
            registry: Arc::default(),
            callbacks,
        },
        search_tool_router: None,
        reconcile_lock: &lock,
        store: None,
    });
    let database = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::default(),
        reconnect: None,
    };
    World {
        config_params: config_params(&base.values, Some(&database)),
        base,
        overlay,
        database,
        object_sync,
        lock,
        registries: registries(),
    }
}

fn reload_inputs(base: &Base) -> ReloadInputs {
    let failures = ProxyLoggingFailureSink {
        logging: Arc::clone(&base.logging),
        redactor: Arc::new(AlertRedactor::default()),
    };
    ReloadInputs {
        periodic_reloads: Arc::new(PeriodicReloads::new(
            &CatalogProvenance::default(),
            DateTime::<Utc>::UNIX_EPOCH,
        )),
        reload_sources: ReloadSources {
            clock: Arc::new(RequestClock),
            cost_map: Arc::new(Idle),
            beta_headers: Arc::new(Idle),
        },
        cache_settings: Arc::new(CacheSettingsManager::default()),
        cache_reinit: Arc::new(Idle),
        selection: SelectingSecretManager {
            manager: Arc::clone(&base.secrets.manager),
            settings: KeyManagementSettings::default(),
            ssl_verify: None,
        },
        clock: Arc::new(SystemWriteClock),
        pause: Arc::new(TokioPause),
        failures: Arc::new(failures),
        websearch: Arc::new(WebsearchCallbacks::new(base.logging.as_ref())),
        semantic_filter: Arc::new(SemanticFilterSlotReload::new(base.logging.as_ref())),
        semantic_filter_router: None,
    }
}

fn object_rows(database: &DatabaseHandle) -> DatabaseObjectRows {
    let factories = GuardrailFactories::new(Arc::new(Idle), Arc::new(Idle));
    let settings = HandlerSettings {
        strict_modes: true,
        global_skip_tool_message: false,
    };
    let handler = InMemoryGuardrailHandler::new(
        factories,
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
        settings,
    );
    let guardrail_rows = DatabaseGuardrailRows::new(
        Arc::default(),
        Arc::default(),
        Arc::clone(&database.availability),
        redis_config_change_publisher::<TableError>(None),
    );
    let runtime = GuardrailRuntime::new(handler, GuardrailRegistry::new(guardrail_rows));
    DatabaseObjectRows::new(
        database.clone(),
        Arc::new(runtime),
        Arc::default(),
        Arc::default(),
        Arc::default(),
    )
}

fn job_handles() -> BackgroundJobHandles {
    let tick: JobFn = Arc::new(|| -> BoxFuture<'static, ()> { Box::pin(async {}) });
    let held = Arc::clone(&tick);
    let factory: LockedJobFactory = Arc::new(move |_lock| Arc::clone(&held));
    BackgroundJobHandles {
        budget_reset: Arc::clone(&factory),
        update_spend: Arc::clone(&tick),
        update_daily_tag_spend: Arc::clone(&tick),
        spend_logs_monitor: None,
        periodic_reload: Arc::clone(&tick),
        fallback_stats: factory,
        cleanup: tick,
    }
}

fn job_parts(world: &World) -> JobParts {
    let current = live_general_settings(Arc::clone(&world.overlay.state));
    let flush: GatewayFlush = Arc::new(
        |_requests: Arc<GatewayRequestAccumulator>| -> BoxFuture<'static, ()> {
            Box::pin(async {})
        },
    );
    JobParts {
        additional_caches: Vec::new(),
        byok_credentials: Arc::clone(&world.registries.mcp.byok_credentials),
        logging: Arc::clone(&world.base.logging),
        tasks: world.base.tasks.clone(),
        clock: Arc::new(JobSystemClock),
        defaults: JobDefaults {
            coalesce: true,
            misfire_grace_seconds: 3_600_u64,
            max_instances: 1_u32,
        },
        spend_lock: Arc::new(Idle),
        current_general_settings: current,
        gateway_flush: flush,
        gateway_requests: Arc::new(GatewayRequestAccumulator::default()),
        handles: job_handles(),
        heartbeat: Arc::new(Idle),
        prometheus_budget: PrometheusBudget {
            settings: PrometheusBudgetSettings::default(),
            refresh: None,
        },
        ptu_rollup: Arc::new(Idle),
        spend_capture_rate: Arc::new(Idle),
        spend_exports: Arc::new(Idle),
    }
}

async fn reloaded(state: &Arc<AsyncMutex<OverlayState>>) -> Option<JsonValue> {
    let held = state.lock().await;
    let live = held.live_config();
    let config = live.lock().await;
    let value = config.general_settings.get(RELOADED_KEY).cloned();
    drop(config);
    drop(held);
    value
}

#[tokio::test]
async fn overlay_object_sync_and_deployment_sync_share_one_state_and_environment() {
    let world = world();
    let inputs = world.deployment();
    let ports = sync_ports(&inputs);
    let data = reconcile_data(&inputs);
    assert_eq!(Arc::strong_count(&world.registries.strategies), 2);
    assert!(Arc::ptr_eq(&ports.overlay, &world.overlay.state));
    assert!(Arc::ptr_eq(&ports.config, &world.overlay.port));
    assert!(Arc::ptr_eq(
        &world.object_sync.overlay,
        &world.overlay.state
    ));
    assert!(Arc::ptr_eq(
        &world.object_sync.environment,
        &world.base.environment
    ));
    assert!(Arc::ptr_eq(&data.environment, &world.base.environment));
    let params: Arc<dyn ConfigParams> = Arc::<CachedConfigParams>::clone(&world.config_params);
    assert!(Arc::ptr_eq(&ports.config_params, &params));
    assert!(Arc::ptr_eq(&ports.registry, &world.registries.credentials));
    assert!(world.object_sync.database.is_none());
    let startup: ConfigMap = serde_json::from_str(STARTUP_CONFIG).unwrap();
    let expected = startup
        .get("general_settings")
        .and_then(|general| general.get("pass_through_endpoints"));
    let held = world
        .overlay
        .state
        .lock()
        .await
        .startup_pass_through
        .clone();
    assert_eq!(Some(&JsonValue::Array(held)), expected);
    let _guard = world.lock.lock().await;
    world.object_sync.reconcile_lock.try_lock().unwrap_err();
}

#[tokio::test]
async fn the_reconcile_data_holds_the_shared_cipher_installer_and_effects() {
    let world = world();
    let data = reconcile_data(&world.deployment());
    assert!(Arc::ptr_eq(&data.cipher, &world.base.values.cipher));
    assert!(Arc::ptr_eq(&data.warnings, &world.base.values.warnings));
    let installer: Arc<dyn PassThroughInstaller> =
        Arc::<RouteInstaller>::clone(&world.overlay.installer);
    assert!(Arc::ptr_eq(&data.installer, &installer));
    let cache: Arc<dyn CacheMaxSize + Send + Sync> =
        Arc::<AuthCache<DualCache<LocalMemoryOps>>>::clone(&world.registries.auth_cache);
    assert!(Arc::ptr_eq(&data.effects.cache, &cache));
    assert!(Arc::ptr_eq(
        &data.effects.plugins,
        &world.registries.plugins
    ));
    assert!(Arc::ptr_eq(
        &data.effects.job,
        &world.registries.cleanup_job
    ));
    assert!(Arc::ptr_eq(
        &data.effects.scheduler,
        &world.base.values.cleanup_scheduler
    ));
    assert_eq!(data.effects.timezone.as_deref(), Some(TIMEZONE));
    assert_eq!(data.effects.identity, IDENTITY);
}

#[tokio::test]
async fn a_reload_through_the_overlay_port_is_seen_by_the_next_deployment_read() {
    let world = world();
    let ports = sync_ports(&world.deployment());
    assert_eq!(reloaded(&ports.overlay).await, None);
    world.overlay.port.reload_config().await.unwrap();
    assert_eq!(reloaded(&ports.overlay).await, Some(JsonValue::Bool(true)));
}

// add_deployment reloads the config before its model read gives up, so the reloaded key shows the call happened
#[rstest]
#[case::with_a_database(true, Some(JsonValue::Bool(true)))]
#[case::without_a_database(false, None)]
#[tokio::test]
async fn the_sync_port_reaches_add_deployment_only_with_a_database(
    #[case] with_database: bool,
    #[case] expected: Option<JsonValue>,
) {
    let world = world();
    let port = SyncPortAdapter {
        sync: build_deployment_sync(&world.deployment()),
        database: with_database.then(|| world.database.clone()),
    };
    port.add_deployment().await;
    assert_eq!(reloaded(&world.overlay.state).await, expected);
}

#[tokio::test]
async fn a_settings_reload_evict_reaches_the_next_deployment_config_param_read() {
    let world = world();
    let ports = sync_ports(&world.deployment());
    let options = CacheOptions {
        ttl: None,
        local_only: true,
        refresh_ttl: false,
    };
    let key = format!("{CONFIG_CACHE_PREFIX}{EVICTED_PARAM}");
    let marker = Json::Text(MISS_MARKER.to_owned());
    world
        .base
        .values
        .config_cache
        .async_set_cache(&key, &marker, options)
        .await;
    assert_eq!(ports.config_params.read(EVICTED_PARAM).await.unwrap(), None);
    let reloads = settings_reloads(
        &world.base.values,
        &world.database,
        &world.base.environment,
        reload_inputs(&world.base),
    );
    reloads.config_view().evict(EVICTED_PARAM).await.unwrap();
    let error = ports.config_params.read(EVICTED_PARAM).await.unwrap_err();
    assert_eq!(error.name, EVICTED_PARAM);
}

#[rstest]
#[case::with_a_database(true)]
#[case::without_a_database(false)]
#[tokio::test]
async fn the_read_through_exists_only_with_a_database(#[case] with_database: bool) {
    let world = world();
    let sync = build_deployment_sync(&world.deployment());
    let database = with_database.then(|| world.database.clone());
    let config = Arc::new(ProxyConfigState::new(PathBuf::new(), true));
    let read_through = build_read_through(&ReadThroughInputs {
        database: database.as_ref(),
        deployment_sync: &sync,
        router: &world.registries.router,
        reconcile_lock: &world.lock,
        proxy_config: &config,
    });
    assert_eq!(read_through.is_some(), with_database);
    assert_eq!(Arc::strong_count(&sync) > 1, with_database);
    assert_eq!(Arc::strong_count(&config) > 1, with_database);
}

#[rstest]
#[case::with_slack_alerting(true)]
#[case::without_slack_alerting(false)]
#[tokio::test]
async fn the_job_inputs_carry_the_same_deployment_sync_and_router(#[case] with_slack: bool) {
    let world = world();
    let sync = build_deployment_sync(&world.deployment());
    let inputs = job_inputs(&world.job_shared(&sync), job_parts(&world)).await;
    assert!(Arc::ptr_eq(&inputs.router, &world.registries.router));
    // the sync steps, the auth invalidation and the tuning gate each hold the one DeploymentSync
    assert_eq!(Arc::strong_count(&sync), 4_usize);
    let params: Arc<dyn ConfigParams> = Arc::<CachedConfigParams>::clone(&world.config_params);
    assert!(Arc::ptr_eq(&inputs.config_params, &params));
    if with_slack {
        let args = serde_json::from_str(r#"{"user_spend_check_interval":71}"#).unwrap();
        let update = ProxyLoggingUpdate {
            alerting: Some(vec![AlertDestination::Slack]),
            alerting_threshold: None,
            alert_types: None,
            alerting_args: Some(args),
            alert_to_webhook_url: None,
            alert_type_config: None,
            redis_cache: None,
        };
        values::update_values(&world.base.logging, update).unwrap();
    }
    let interval = (inputs.current_alerting)().map(|slack| slack.args.user_spend_check_interval);
    assert_eq!(interval, with_slack.then_some(71));
    assert_eq!(
        inputs.environment.get(ENV_NAME).map(String::as_str),
        Some(IDENTITY)
    );
    assert!(
        inputs
            .general_settings
            .get("pass_through_endpoints")
            .is_some()
    );
    assert_eq!(inputs.cleanup_timezone.as_deref(), Some(TIMEZONE));
    assert_eq!(inputs.stagger_identity, IDENTITY);
    inputs.deployment_sync.add_deployment().await;
    assert_eq!(
        reloaded(&world.overlay.state).await,
        Some(JsonValue::Bool(true))
    );
}

async fn publish_to_subscriber(redis: &RedisCache, message: &Invalidation) {
    let publisher = redis.transport.pubsub_client().await.unwrap();
    let payload = encode(message);
    // Redis discards a publish that races the subscriber's first SUBSCRIBE.
    while publisher
        .publish(INVALIDATION_CHANNEL, &payload)
        .await
        .unwrap()
        == 0
    {
        sleep(Duration::from_millis(5)).await;
    }
}

#[rstest]
#[case::delete(None)]
#[case::value(Some(0.0_f64))]
#[tokio::test]
async fn auth_invalidation_evicts_the_registry_byok_cache(#[case] new_value: Option<f64>) {
    let fixture = RedisFixture::start().await.unwrap();
    let redis = redis_cache(&fixture).await;
    let world = world();
    let sync = build_deployment_sync(&world.deployment());
    let mut shared = world.job_shared(&sync);
    shared.redis = Some(&redis);
    let mut parts = job_parts(&world);
    let counters = Arc::new(LocalMemoryOps::new(1024, Arc::new(|| 0.0_f64)).unwrap());
    parts.additional_caches.push(Arc::clone(&counters));
    let inputs = job_inputs(&shared, parts).await;
    let cache = &world.registries.mcp.byok_credentials;
    cache.cache_byok_credential("user:1", "server", None);
    cache.cache_byok_credential("user:2", "server", None);
    let cached = |user: &str| cache.get_cached_byok_credential(user, "server").is_some();
    assert!(cached("user:1"));
    let message = Invalidation {
        cache_key: "mcp_byok_credential:user:1:server".to_owned(),
        new_value,
        ttl: None,
    };
    counters
        .set_cache(&message.cache_key, CacheValue::Integer(1), None)
        .unwrap();
    inputs.auth_invalidation.start();
    let delivered = timeout(Duration::from_secs(5), async {
        publish_to_subscriber(&redis, &message).await;
        while cached("user:1") {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    sync.stop_auth_invalidation().await;
    delivered.expect("the subscriber should evict the cached absence before its TTL");
    assert!(cached("user:2"));
    assert_eq!(
        counters.get_cache(&message.cache_key).unwrap(),
        new_value.map(CacheValue::Float)
    );
}

#[tokio::test]
async fn the_object_store_loaders_report_the_missing_database() {
    let world = world();
    let store = world.store();
    store.sync_policies_from_db().await.unwrap_err();
    store.sync_attachments_from_db().await.unwrap_err();
    store.get_all_agents_from_db().await.unwrap_err();
    store.get_all_prompts_from_db().await.unwrap_err();
    store.get_all_search_tools_from_db().await.unwrap_err();
    store.sync_tool_policy_from_db().await.unwrap_err();
    store.get_config_param(EVICTED_PARAM).await.unwrap_err();
}

#[tokio::test]
async fn the_object_store_reloads_log_their_database_failures() {
    let world = world();
    let store = world.store();
    let (logs, _guard) = capture_logs();
    store.sync_guardrails_from_db().await;
    store.reload_beta_headers().await;
    store.reload_sso_settings().await;
    store.reload_cache_settings().await;
    let text = logs.contents();
    assert!(
        text.contains("guardrail poll could not read the database"),
        "{text}"
    );
    assert!(
        text.contains("Error in _check_and_reload_anthropic_beta_headers:"),
        "{text}"
    );
    assert!(
        text.contains("ProxyConfig:_init_sso_settings_in_db - "),
        "{text}"
    );
    assert!(
        text.contains("CacheSettingsManager::init_cache_settings_in_db - "),
        "{text}"
    );
}

#[tokio::test]
async fn the_object_store_hook_and_secret_reloads_log_their_database_failures() {
    let world = world();
    let store = world.store();
    let (logs, _guard) = capture_logs();
    store.reload_semantic_filter().await;
    store.reload_websearch_interception().await;
    store.reload_vault_config().await;
    store.reload_cyberark_config().await;
    let text = logs.contents();
    assert!(
        text.contains("Error initializing semantic filter settings from DB:"),
        "{text}"
    );
    assert!(
        text.contains("Error initializing web search interception settings from DB:"),
        "{text}"
    );
    assert!(
        text.contains("Error loading Hashicorp Vault config override from DB:"),
        "{text}"
    );
    assert!(
        text.contains("Error loading CyberArk config override from DB:"),
        "{text}"
    );
}

#[tokio::test]
async fn the_object_store_registers_the_startup_pass_through_routes() {
    let world = world();
    // the reloaded file has no stored list, so only the startup list build_overlay kept can register the route
    world.overlay.port.reload_config().await.unwrap();
    world.store().initialize_pass_through().await.unwrap();
    let routes = world
        .base
        .pass_through
        .routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(
        routes
            .endpoints
            .values()
            .any(|params| params.target == ROUTE_TARGET)
    );
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(routes);
}

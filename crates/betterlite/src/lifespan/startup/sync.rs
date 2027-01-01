use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::tool_spend::TokioPause;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::state::auth_request_policy::RunningSettings;
use betterlite_server::state::shared::SharedConfigSync;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_server_ops::reload_routes::ports::ReloadConfigStore;
use betterlite_server_ops::server_registries::PassThroughState;
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
// ast-grep-ignore: no-long-names
use betterlite_server_passthrough::passthrough::route_registration::initialize_pass_through_endpoints;
use tokio::sync::Mutex as AsyncMutex;

use self::objects::Loaders;
use super::loading::{ConfigRead, Loaded};
use super::model_sync::ModelSyncParts;
use super::runner::Booting;
use super::shared::Shared;
use crate::background_jobs::bodies::ports::ReloadRowsPort;
use crate::background_jobs::register::reloads::storage_override;
use crate::db_config_overlay::route_installer::decode_endpoints;
use crate::db_config_overlay::runtime_sink::redaction::AlertRedactor;
use crate::db_config_overlay::runtime_sink::{
    DatabaseConfigRows, LiveRuntimeSink, ProxyLoggingFailureSink,
};
use crate::db_object_sync::DbObjectSync;
use crate::db_object_sync::prompts::Prompts;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::config_load::non_llm::LoadedNonLlm;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::ports::Env;
use crate::lifespan::started::config_sync::ConfigSync;
use crate::lifespan::sync_wiring::error::SyncWiringError;
use crate::lifespan::sync_wiring::object_store::DatabaseObjectStore;
use crate::lifespan::sync_wiring::object_sync::{ObjectSyncInputs, build_object_sync};
use crate::lifespan::sync_wiring::overlay::{OverlayBuild, OverlayInputs, build_overlay};
use crate::lifespan::sync_wiring::values::SyncValues;

mod objects;
mod tests;

// what LiteLLM's one ProxyConfig reads: the file read once, the settings stores and the LiteLLM_Config rows
pub(super) struct FileOverlay<'inputs> {
    pub(super) values: &'inputs SyncValues,
    pub(super) read: ConfigRead,
    pub(super) store_model_in_db: bool,
    pub(super) secrets: &'inputs Arc<SecretLookup>,
    pub(super) python_hooks: &'inputs Arc<PythonHooks>,
    pub(super) logging: &'inputs Arc<ProxyLogging>,
    pub(super) environment: &'inputs Arc<AsyncMutex<Env>>,
    pub(super) database: Option<&'inputs DatabaseHandle>,
}

// right after the database opens and before the Redis selection, so the rows exist only over an opened database
pub(super) async fn step(
    booting: &Booting<'_, '_>,
    shared: &Shared,
    (loaded, mut read): (&Loaded, ConfigRead),
    non_llm: &LoadedNonLlm,
    model: &ModelSyncParts,
) -> Result<ConfigSync, LifespanError> {
    let inputs = &*booting.runner.inputs;
    let database = booting.opened.as_ref().map(|open| &open.handle);
    let loaders = Loaders {
        inputs,
        shared,
        loaded,
        model,
        non_llm,
    };
    let config_path = read.config_file_path.take();
    let feed = FileOverlay {
        values: &loaded.values,
        read,
        store_model_in_db: loaded.proxy_config.store_model_in_db
            || (database.is_some() && storage_override(model.config_params.as_ref()).await),
        secrets: &shared.secrets,
        python_hooks: &shared.python_hooks,
        logging: &shared.proxy_logging,
        environment: &shared.environment,
        database,
    };
    let overrides = Arc::new(RuntimeOverrides::default());
    let overlay = file_overlay(feed, &non_llm.pass_through, &overrides)?;
    let live = seed_live_settings(&overlay, &loaded.proxy_config).await;
    install_routes(
        &overlay,
        &non_llm.pass_through,
        shared,
        config_path.as_deref(),
    )
    .await?;
    Ok(build_sync(&loaders, database, overlay, overrides, live))
}

// The startup stores keep declarations separate from secrets. Only the storage decision can change when the database opens.
async fn seed_live_settings(
    overlay: &OverlayBuild,
    startup: &ProxyConfigState,
) -> (Arc<AsyncMutex<ProxyConfigState>>, Arc<RunningSettings>) {
    let mut initial = startup.settings_snapshot().await;
    let state = overlay.state.lock().await;
    let live = state.live_config();
    let policy = Arc::clone(&state.policy);
    drop(state);
    let mut config = live.lock().await;
    initial.store_model_in_db = config.store_model_in_db;
    *config = initial;
    policy.publish(&config);
    drop(config);
    (live, policy)
}

fn build_sync(
    loaders: &Loaders<'_>,
    database: Option<&DatabaseHandle>,
    overlay: OverlayBuild,
    runtime_overrides: Arc<RuntimeOverrides>,
    (live_config, policy): (Arc<AsyncMutex<ProxyConfigState>>, Arc<RunningSettings>),
) -> ConfigSync {
    let values = &loaders.loaded.values;
    let store = database.map(|handle| loaders.store(handle, &overlay));
    // DbObjectSync keeps the store as a trait object, so the routes take the timer's rows before it does
    let rows = store
        .as_ref()
        .map(|built| Arc::new(built.reloads.reload_config_rows()));
    let reload_config = rows
        .clone()
        .map(|shared| -> Arc<dyn ReloadConfigStore> { shared });
    let reload_rows = rows.map(|shared| -> Arc<dyn ReloadRowsPort> { shared });
    let object_sync = sync_objects(loaders, &overlay, store);
    ConfigSync {
        overlay: overlay.state,
        route_installer: overlay.installer,
        object_sync: Arc::clone(&object_sync),
        shared: SharedConfigSync {
            policy,
            search_reload: Some(object_sync),
            pass_through: Arc::clone(&loaders.non_llm.pass_through),
            config_overlay: overlay.port,
            runtime_overrides,
            live_config,
            cipher: Arc::clone(&values.cipher),
            config_cache: Arc::clone(&values.config_cache),
            config_ttl_seconds: values.config_ttl_seconds,
        },
        reload_config,
        reload_rows,
    }
}

fn sync_objects(
    loaders: &Loaders<'_>,
    overlay: &OverlayBuild,
    store: Option<DatabaseObjectStore>,
) -> Arc<DbObjectSync> {
    let prompts = &loaders.loaded.prompts;
    let router = loaders.shared.router.get();
    build_object_sync(ObjectSyncInputs {
        overlay: &overlay.state,
        environment: &loaders.shared.environment,
        agents: &loaders.non_llm.agents,
        vector_stores: &loaders.non_llm.vector_stores,
        prompts: Prompts {
            registry: Arc::clone(&prompts.registry),
            callbacks: Arc::clone(&prompts.callbacks),
        },
        search_tool_router: router.map(|installed| Arc::clone(&installed.search_tools)),
        reconcile_lock: &loaders.shared.model_reconcile_lock,
        store,
    })
}

async fn install_routes(
    overlay: &OverlayBuild,
    pass_through: &PassThroughState,
    shared: &Shared,
    config_path: Option<&str>,
) -> Result<(), LifespanError> {
    let (secrets, environment) = (&shared.secrets, &shared.environment);
    // load_config registers the file's list with its path; RouteInstaller::install passes none
    let startup = overlay.state.lock().await.startup_pass_through.clone();
    if !startup.is_empty() {
        let endpoints = decode_endpoints(&startup)
            .map_err(|error| StepError::new("pass_through_endpoints", error))?;
        let current = environment.lock().await.clone();
        let routes = &pass_through.routes;
        // ast-grep-ignore: no-long-names
        initialize_pass_through_endpoints(routes, &endpoints, config_path, secrets, &current)
            .await
            .map_err(|error| StepError::new("pass_through_endpoints", error))?;
    }
    Ok(())
}

// get_config reads the LiteLLM_Config rows only with a prisma_client
fn file_overlay(
    feed: FileOverlay<'_>,
    pass_through: &Arc<PassThroughState>,
    overrides: &Arc<RuntimeOverrides>,
) -> Result<OverlayBuild, SyncWiringError> {
    let logging = feed.logging;
    let rows = feed.database.map(|handle| DatabaseConfigRows {
        stores: RoutedStores::from(handle),
        clock: Arc::new(SystemWriteClock),
        pause: Arc::new(TokioPause),
        failures: failures(logging),
    });
    build_overlay(OverlayInputs {
        values: feed.values,
        file_config: &feed.read.file,
        source: feed.read.source,
        store_model_in_db: feed.store_model_in_db,
        secrets: feed.secrets.as_ref(),
        python_hooks: feed.python_hooks,
        sink: LiveRuntimeSink {
            logging: Arc::clone(logging),
            overrides: Arc::clone(overrides),
        },
        environment: feed.environment,
        pass_through,
        rows,
    })
}

fn failures(logging: &Arc<ProxyLogging>) -> Arc<ProxyLoggingFailureSink> {
    Arc::new(ProxyLoggingFailureSink {
        logging: Arc::clone(logging),
        redactor: Arc::new(AlertRedactor::default()),
    })
}

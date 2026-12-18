use std::path::Path;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::tool_spend::TokioPause;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::server_registries::PassThroughState;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
// ast-grep-ignore: no-long-names
use betterlite_server_passthrough::passthrough::route_registration::initialize_pass_through_endpoints;
use tokio::sync::Mutex as AsyncMutex;

use super::loading::{ConfigRead, Loaded};
use super::runner::Booting;
use super::shared::Shared;
use crate::db_config_overlay::route_installer::decode_endpoints;
use crate::db_config_overlay::runtime_sink::redaction::AlertRedactor;
use crate::db_config_overlay::runtime_sink::{
    DatabaseConfigRows, LiveRuntimeSink, ProxyLoggingFailureSink,
};
use crate::db_object_sync::prompts::Prompts;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::config_load::non_llm::LoadedNonLlm;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::ports::Env;
use crate::lifespan::started::config_sync::ConfigSync;
use crate::lifespan::sync_wiring::error::SyncWiringError;
use crate::lifespan::sync_wiring::object_sync::{ObjectSyncInputs, build_object_sync};
use crate::lifespan::sync_wiring::overlay::{OverlayBuild, OverlayInputs, build_overlay};
use crate::lifespan::sync_wiring::values::SyncValues;

mod tests;

// what LiteLLM's one ProxyConfig reads: the file read once, the settings stores and the LiteLLM_Config rows
pub(super) struct FileOverlay<'inputs> {
    pub(super) values: &'inputs SyncValues,
    pub(super) read: ConfigRead,
    pub(super) store_model_in_db: bool,
    pub(super) secrets: &'inputs Arc<SecretLookup>,
    pub(super) logging: &'inputs Arc<ProxyLogging>,
    pub(super) environment: &'inputs Arc<AsyncMutex<Env>>,
    pub(super) database: Option<&'inputs DatabaseHandle>,
}

pub(super) struct SyncInputs<'inputs> {
    pub(super) overlay: FileOverlay<'inputs>,
    pub(super) pass_through: Arc<PassThroughState>,
    pub(super) agents: &'inputs Arc<AgentRegistry>,
    pub(super) prompts: Prompts,
    pub(super) search_tools: Option<Arc<SearchToolList>>,
    pub(super) reconcile_lock: &'inputs ModelReconcileLock,
}

// right after the database opens and before the Redis selection, so the rows exist only over an opened database
pub(super) async fn step(
    booting: &Booting<'_, '_>,
    shared: &Shared,
    loaded: &Loaded,
    read: ConfigRead,
    non_llm: &LoadedNonLlm,
) -> Result<ConfigSync, LifespanError> {
    let settings = &booting.runner.inputs.config.sections.model_public_settings;
    let overlay = FileOverlay {
        values: &loaded.values,
        read,
        store_model_in_db: settings.store_model_in_db,
        secrets: &shared.secrets,
        logging: &shared.proxy_logging,
        environment: &shared.environment,
        database: booting.opened.as_ref().map(|open| &open.handle),
    };
    let router = shared.router.get();
    build_sync(SyncInputs {
        overlay,
        pass_through: Arc::clone(&non_llm.pass_through),
        agents: &non_llm.agents,
        prompts: Prompts {
            registry: Arc::clone(&loaded.prompts.registry),
            callbacks: Arc::clone(&loaded.prompts.callbacks),
        },
        search_tools: router.map(|installed| Arc::clone(&installed.search_tools)),
        reconcile_lock: &shared.model_reconcile_lock,
    })
    .await
}

pub(super) async fn build_sync(inputs: SyncInputs<'_>) -> Result<ConfigSync, LifespanError> {
    let runtime_overrides = Arc::new(RuntimeOverrides::default());
    let (secrets, environment) = (inputs.overlay.secrets, inputs.overlay.environment);
    let config_path = inputs.overlay.read.source.config_file_path.clone();
    let overlay = file_overlay(inputs.overlay, &inputs.pass_through, &runtime_overrides)?;
    // load_config registers the file's list with its path; RouteInstaller::install passes none
    let startup = overlay.state.lock().await.startup_pass_through.clone();
    if !startup.is_empty() {
        let endpoints = decode_endpoints(&startup)
            .map_err(|error| StepError::new("pass_through_endpoints", error))?;
        let path = config_path.as_deref().map(Path::to_string_lossy);
        let current = environment.lock().await.clone();
        let routes = &inputs.pass_through.routes;
        // ast-grep-ignore: no-long-names
        initialize_pass_through_endpoints(routes, &endpoints, path.as_deref(), secrets, &current)
            .map_err(|error| StepError::new("pass_through_endpoints", error))?;
    }
    let object_sync = build_object_sync(ObjectSyncInputs {
        overlay: &overlay.state,
        environment,
        agents: inputs.agents,
        prompts: inputs.prompts,
        search_tool_router: inputs.search_tools,
        reconcile_lock: inputs.reconcile_lock,
        store: None,
    });
    Ok(ConfigSync {
        pass_through: inputs.pass_through,
        overlay: overlay.state,
        config_overlay: overlay.port,
        runtime_overrides,
        route_installer: overlay.installer,
        object_sync,
    })
}

// get_config reads the LiteLLM_Config rows only with a prisma_client
fn file_overlay(
    feed: FileOverlay<'_>,
    pass_through: &Arc<PassThroughState>,
    overrides: &Arc<RuntimeOverrides>,
) -> Result<OverlayBuild, SyncWiringError> {
    let logging = feed.logging;
    let rows = feed.database.map(|handle| DatabaseConfigRows {
        store: Arc::clone(&handle.store),
        clock: Arc::new(SystemWriteClock),
        pause: Arc::new(TokioPause),
        failures: Arc::new(ProxyLoggingFailureSink {
            logging: Arc::clone(logging),
            redactor: Arc::new(AlertRedactor::default()),
        }),
    });
    build_overlay(OverlayInputs {
        values: feed.values,
        file_config: &feed.read.file,
        source: feed.read.source,
        store_model_in_db: feed.store_model_in_db,
        secrets: feed.secrets.as_ref(),
        sink: LiveRuntimeSink {
            logging: Arc::clone(logging),
            overrides: Arc::clone(overrides),
        },
        environment: feed.environment,
        pass_through,
        rows,
    })
}

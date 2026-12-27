use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::state::auth_request_policy::RunningSettings;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPort;
use betterlite_server_ops::server_registries::PassThroughState;
use tokio::sync::Mutex as AsyncMutex;

use super::error::SyncWiringError;
use super::values::SyncValues;
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::config_boot::raw_secret_manager::RawSecretManager;
use crate::db_config_overlay::port::{OverlayParts, OverlayPortAdapter};
use crate::db_config_overlay::reload::{finish_reload, reload_stores};
use crate::db_config_overlay::route_installer::RouteInstaller;
use crate::db_config_overlay::runtime_sink::{DatabaseConfigRows, LiveRuntimeSink};
use crate::db_config_overlay::source::ConfigSource;
use crate::db_config_overlay::state::{OverlayDatabase, OverlayState, PASS_THROUGH_ENDPOINTS};

const GENERAL_SETTINGS: &str = "general_settings";

pub struct OverlayInputs<'inputs> {
    pub values: &'inputs SyncValues,
    // get_config's answer at startup, after its os.environ references resolved
    pub file_config: &'inputs ConfigMap,
    pub source: ConfigSource,
    pub store_model_in_db: bool,
    pub secrets: &'inputs SecretLookup,
    pub python_hooks: &'inputs Arc<PythonHooks>,
    pub sink: LiveRuntimeSink,
    pub environment: &'inputs Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub pass_through: &'inputs Arc<PassThroughState>,
    pub rows: Option<DatabaseConfigRows>,
}

pub struct OverlayBuild {
    pub state: Arc<AsyncMutex<OverlayState>>,
    pub port: Arc<dyn ConfigOverlayPort>,
    pub installer: Arc<RouteInstaller>,
}

// load_config's settings stores and resolved runtime values, config_passthrough_endpoints, then the one worker every reload and serve goes through
pub fn build_overlay(inputs: OverlayInputs<'_>) -> Result<OverlayBuild, SyncWiringError> {
    let startup = startup_endpoints(inputs.file_config);
    let config_path = inputs.source.config_file_path.clone().unwrap_or_default();
    let config = proxy_config(inputs.file_config, config_path, inputs.store_model_in_db)?;
    let state = OverlayState {
        policy: Arc::new(RunningSettings::from(&config)),
        config: Arc::new(AsyncMutex::new(config)),
        secrets: RawSecretManager {
            lookup: inputs.secrets.clone(),
            settings: None,
            python_hooks: Arc::clone(inputs.python_hooks),
        },
        runtime: Arc::new(inputs.sink),
        startup_pass_through: startup.clone(),
        warned_shadowed: BTreeSet::new(),
        cleanup: CleanupScheduleState::default(),
    };
    let shared = Arc::new(AsyncMutex::new(state));
    let installer = Arc::new(RouteInstaller::new(
        Arc::clone(inputs.pass_through),
        inputs.secrets.clone(),
        Arc::clone(inputs.environment),
        startup,
    ));
    let adapter = OverlayPortAdapter::start(OverlayParts {
        state: Arc::clone(&shared),
        source: inputs.source,
        database: inputs.rows.map(|rows| OverlayDatabase {
            rows: Arc::new(rows),
            cipher: Arc::clone(&inputs.values.cipher),
            warnings: Arc::clone(&inputs.values.warnings),
        }),
        environment: Arc::clone(inputs.environment),
        installer: Arc::<RouteInstaller>::clone(&installer),
        workers: Arc::clone(&inputs.values.workers),
        tracebacks: inputs.values.tracebacks.clone(),
    });
    Ok(OverlayBuild {
        state: shared,
        port: Arc::new(adapter),
        installer,
    })
}

// get_config's settings stores and resolved runtime values over the file config
pub fn proxy_config(
    file_config: &ConfigMap,
    config_file_path: PathBuf,
    store_model_in_db: bool,
) -> Result<ProxyConfigState, SyncWiringError> {
    let mut config = ProxyConfigState::new(config_file_path, store_model_in_db);
    reload_stores(&mut config, file_config)
        .map_err(|source| SyncWiringError::Overlay { source })?;
    let _startup = finish_reload(&mut config, file_config.clone());
    Ok(config)
}

// general_settings.pass_through_endpoints as the file wrote it; anything but a list is no startup list
fn startup_endpoints(file_config: &ConfigMap) -> Vec<JsonValue> {
    file_config
        .get(GENERAL_SETTINGS)
        .and_then(|general| general.get(PASS_THROUGH_ENDPOINTS))
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default()
}

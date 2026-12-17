use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::ports::OidcTokenCache;
use betterlite_server::server_registries::PassThroughState;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPort;
use tokio::sync::Mutex as AsyncMutex;

use super::error::SyncWiringError;
use super::values::SyncValues;
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::config_boot::raw_secret_manager::RawSecretManager;
use crate::db_config_overlay::error::OverlayError;
use crate::db_config_overlay::port::{OverlayParts, OverlayPortAdapter};
use crate::db_config_overlay::reload::{finish_reload, reload_stores};
use crate::db_config_overlay::route_installer::RouteInstaller;
use crate::db_config_overlay::runtime_sink::{DatabaseConfigRows, LiveRuntimeSink};
use crate::db_config_overlay::source::ConfigSource;
use crate::db_config_overlay::state::{
    OverlayDatabase, OverlayState, PASS_THROUGH_ENDPOINTS, store_mut,
};

const GENERAL_SETTINGS: &str = "general_settings";

pub struct OverlayInputs<'inputs> {
    pub values: &'inputs SyncValues,
    // get_config's answer at startup, after its os.environ references resolved
    pub file_config: &'inputs ConfigMap,
    pub source: ConfigSource,
    pub store_model_in_db: bool,
    pub secrets: &'inputs SecretLookup,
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
    let mut state = OverlayState {
        config: ProxyConfigState::new(config_path, inputs.store_model_in_db),
        secrets: RawSecretManager::new(inputs.secrets.clone()),
        runtime: Arc::new(inputs.sink),
        startup_pass_through: startup.clone(),
        warned_shadowed: BTreeSet::new(),
        cleanup: CleanupScheduleState::default(),
    };
    load_startup_config(&mut state, inputs.file_config, &startup)?;
    let shared = Arc::new(AsyncMutex::new(state));
    let installer = Arc::new(RouteInstaller::new(
        Arc::clone(inputs.pass_through),
        inputs.secrets.clone(),
        Arc::clone(inputs.environment),
        startup,
    ));
    let database = inputs.rows.map(|rows| OverlayDatabase {
        rows: Arc::new(rows),
        cipher: Arc::clone(&inputs.values.cipher),
        warnings: Arc::clone(&inputs.values.warnings),
    });
    let adapter = OverlayPortAdapter::start(OverlayParts {
        state: Arc::clone(&shared),
        source: inputs.source,
        database,
        environment: Arc::clone(inputs.environment),
        installer: Arc::<RouteInstaller>::clone(&installer),
        workers: Arc::clone(&inputs.values.workers),
    });
    Ok(OverlayBuild {
        state: shared,
        port: Arc::new(adapter),
        installer,
    })
}

fn load_startup_config(
    state: &mut OverlayState,
    file_config: &ConfigMap,
    startup: &[JsonValue],
) -> Result<(), SyncWiringError> {
    reload_stores(state, file_config).map_err(|source| SyncWiringError::Overlay { source })?;
    if let Some(general) = store_mut(&mut state.config, Section::GeneralSettings) {
        general
            .insert(PASS_THROUGH_ENDPOINTS, JsonValue::Array(startup.to_vec()))
            .map_err(|source| SyncWiringError::Overlay {
                source: OverlayError::from(source),
            })?;
    }
    let resolved_startup = (file_config.clone(), OidcTokenCache::default());
    let _startup = finish_reload(state, resolved_startup);
    Ok(())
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

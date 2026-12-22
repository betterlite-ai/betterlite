use std::collections::BTreeMap;
use std::iter::once;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::secret_manager_bootstrap::Raw as BootstrapRaw;
use betterlite_config::sections::settings::{
    DbRow, FieldSource, JsonValue, Section, SettingsStore,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

use super::environ::{ResolvedConfig, Resolver, Workers, off_runtime, restore_oidc_tokens};
use super::error::OverlayError;
use super::pass_through::endpoints_beside_db;
use super::rows::apply_db_rows;
use super::scrub::{DbOwnedValues, scrub_resolved_db_values};
use super::source::ConfigSource;
use super::state::{
    OverlayDatabase, OverlayState, PASS_THROUGH_ENDPOINTS, STORE_SECTIONS, settings_mapping,
    store_mut,
};

const GENERAL_SETTINGS: &str = "general_settings";

pub struct PendingReload {
    config: ConfigMap,
    lookup: SecretLookup,
    owned: Vec<(Section, DbOwnedValues)>,
}

// _load_yaml_settings_stores: every store takes the file values, and the serving pass-through list stays
pub fn reload_stores(
    config: &mut ProxyConfigState,
    file_config: &ConfigMap,
) -> Result<(), OverlayError> {
    for section in STORE_SECTIONS {
        if let Some(store) = store_mut(config, section) {
            reload_store(store, section, file_config.get(section.name()))?;
        }
    }
    Ok(())
}

// _reload_settings_store: the file values replace the old ones, the stale row goes, and the serving pass-through list stays
fn reload_store(
    store: &mut SettingsStore,
    section: Section,
    section_config: Option<&JsonValue>,
) -> Result<(), OverlayError> {
    let serving = store.get(PASS_THROUGH_ENDPOINTS).cloned();
    store.load_yaml(settings_mapping(section_config));
    store.apply_db_row(DbRow::from(section), BTreeMap::new());
    if let Some(endpoints) = serving.filter(|_| section.is_resource_list(PASS_THROUGH_ENDPOINTS)) {
        store.insert(PASS_THROUGH_ENDPOINTS, endpoints)?;
    }
    Ok(())
}

// _update_config_from_db's second half: the fetched rows reach the stores, and the environment writes they made come back for the live map
pub async fn apply_stored_rows(
    state: &mut OverlayState,
    stored: Option<(&OverlayDatabase, [Option<JsonValue>; 4])>,
    env: &mut BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    match stored {
        Some((backed, rows)) => apply_db_rows(state, rows, backed, env).await,
        None => BTreeMap::new(),
    }
}

// The rest of get_config's sync half: the sections resolve, and the manager starts before its references do
pub async fn prepare_reload(
    state: &mut OverlayState,
    file_config: &ConfigMap,
    source: &ConfigSource,
    env: &BTreeMap<String, String>,
) -> Result<PendingReload, OverlayError> {
    let live = state.live_config();
    let (config, owned) = {
        let held = live.lock().await;
        let resolved = resolved_config(&held, file_config);
        let owned = db_owned_values(&held);
        drop(held);
        (resolved, owned)
    };
    initialize_secret_manager(state, &config, source, env)?;
    let lookup = state.secrets.lookup.clone();
    Ok(PendingReload {
        config,
        lookup,
        owned,
    })
}

// _check_for_os_environ_vars, off the runtime since a manager read blocks and the lookup is already owned
pub async fn resolve_reload(
    pending: PendingReload,
    environment: BTreeMap<String, String>,
    workers: &Workers,
) -> Result<ResolvedConfig, OverlayError> {
    let PendingReload {
        config,
        lookup,
        owned,
    } = pending;
    let (mut values, oidc_cache) = resolve_on_workers(config, lookup, environment, workers).await?;
    scrub_resolved_db_values(&mut values, &owned);
    Ok((values, oidc_cache))
}

// startup resolves the file's references on the same workers before load_config reads general_settings
pub async fn resolve_startup(
    config: ConfigMap,
    lookup: &SecretLookup,
    environment: BTreeMap<String, String>,
    workers: &Workers,
) -> Result<ConfigMap, OverlayError> {
    let (values, oidc_cache) =
        resolve_on_workers(config, lookup.clone(), environment, workers).await?;
    restore_oidc_tokens(lookup, oidc_cache);
    Ok(values)
}

// _check_for_os_environ_vars, off the runtime since a manager read blocks and the lookup is already owned
async fn resolve_on_workers(
    config: ConfigMap,
    lookup: SecretLookup,
    environment: BTreeMap<String, String>,
    workers: &Workers,
) -> Result<ResolvedConfig, OverlayError> {
    let resolved = off_runtime(workers, move || {
        let mut values = config;
        let outcome = Resolver {
            lookup: &lookup,
            env: &environment,
        }
        .resolve_entries(values.values_mut(), 0);
        outcome.map(|()| (values, lookup.oidc_cache))
    })
    .await?;
    let (values, oidc_cache) = resolved?;
    Ok((values, oidc_cache))
}

pub fn finish_reload(config: &mut ProxyConfigState, resolved: ConfigMap) -> ConfigWithBaseline {
    for section in STORE_SECTIONS {
        let Some(values) = resolved
            .get(section.name())
            .filter(|value| value.is_object())
        else {
            continue;
        };
        if let Some(store) = store_mut(config, section) {
            store.apply_runtime_values(settings_mapping(Some(values)));
        }
    }
    config.replace_snapshot(&resolved);
    ConfigWithBaseline::with_baseline(resolved.clone(), resolved)
}

// _config_with_resolved_settings: a section the file has as a mapping, or one its store holds values for, comes from the store
fn resolved_config(config: &ProxyConfigState, file_config: &ConfigMap) -> ConfigMap {
    let mut resolved_file = file_config.clone();
    for section in STORE_SECTIONS {
        let Some(store) = config.settings_store(section) else {
            continue;
        };
        let file_section = file_config.get(section.name());
        if !file_section.is_some_and(JsonValue::is_object) && store.iter().next().is_none() {
            continue;
        }
        let mut values = store.resolved();
        let config_endpoints = file_section
            .and_then(|fields| fields.get(PASS_THROUGH_ENDPOINTS))
            .filter(|endpoints| !endpoints.is_null());
        let db_endpoints = store.db_value(PASS_THROUGH_ENDPOINTS);
        if config_endpoints.is_some()
            || db_endpoints.is_some_and(JsonValue::is_array)
            || values.contains_key(PASS_THROUGH_ENDPOINTS)
        {
            let db_list = db_endpoints.and_then(JsonValue::as_array);
            let file_list = config_endpoints.and_then(JsonValue::as_array);
            let merged = endpoints_beside_db(
                db_list.map(Vec::as_slice).unwrap_or_default(),
                file_list.map(Vec::as_slice).unwrap_or_default(),
            );
            values.insert(PASS_THROUGH_ENDPOINTS.to_owned(), JsonValue::Array(merged));
        }
        let resolved = JsonValue::Object(values.into_iter().collect());
        resolved_file.insert(section.name().to_owned(), resolved);
    }
    resolved_file
}

// which values a resolved section still takes from a database row, so the scrub covers them again once their references resolve
fn db_owned_values(config: &ProxyConfigState) -> Vec<(Section, DbOwnedValues)> {
    let mut owned = Vec::new();
    for section in STORE_SECTIONS {
        let Some(store) = config.settings_store(section) else {
            continue;
        };
        let keys: Vec<String> = store
            .iter()
            .filter(|(key, _)| *key != PASS_THROUGH_ENDPOINTS)
            .filter(|(key, _)| store.resolution(key).source() == FieldSource::Db)
            .map(|(key, _)| key.to_owned())
            .collect();
        let pass_through_entries = store
            .db_value(PASS_THROUGH_ENDPOINTS)
            .and_then(JsonValue::as_array)
            .map_or(0, Vec::len);
        owned.push((
            section,
            DbOwnedValues {
                keys,
                pass_through_entries,
            },
        ));
    }
    owned
}

// _initialize_secret_manager_from_raw_config: the manager comes up before the references it may hold are resolved
fn initialize_secret_manager(
    state: &mut OverlayState,
    config: &ConfigMap,
    source: &ConfigSource,
    env: &BTreeMap<String, String>,
) -> Result<(), OverlayError> {
    let settings = config.get(GENERAL_SETTINGS);
    let Some(general) = settings.filter(|value| value.is_object()) else {
        return Ok(());
    };
    let wrapped: JsonValue = once((GENERAL_SETTINGS, general.clone())).collect();
    let raw = serde_json::from_value::<BootstrapRaw>(wrapped)
        .map_err(|error| OverlayError::SecretSettings { source: error })?;
    let projection = raw
        .convert(env)
        .map_err(|error| OverlayError::SecretProjection { source: error })?;
    let path = source.config_file_path.as_deref();
    state.secrets.initialize(&projection, path, env, None)?;
    Ok(())
}

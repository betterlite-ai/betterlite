use betterlite_config::sections::settings::Section;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_server_mcp::proxy_config_state::supported_db_objects::should_load_db_object;

use super::DbObjectSync;
use super::ports::DbObjectStore;
use super::{
    ANTHROPIC_BETA_HEADERS, CACHE_SETTINGS, CONFIG_OVERRIDES, SEMANTIC_FILTER_SETTINGS,
    SSO_SETTINGS, WEBSEARCH_SETTINGS,
};
use crate::db_config_overlay::rows::apply_litellm_settings;
use crate::db_config_overlay::scrub::scrub_remote_modules;
use crate::db_config_overlay::state::settings_mapping;

const LITELLM_SETTINGS: &str = "litellm_settings";

// _init_non_llm_objects_in_db's settings reloads: each component owns its failure log, and config_overrides runs Vault then CyberArk
pub(super) async fn sync_settings(db: &dyn DbObjectStore, general: &SettingsStore) {
    if should_load_db_object(general, ANTHROPIC_BETA_HEADERS) {
        db.reload_beta_headers().await;
    }
    if should_load_db_object(general, SSO_SETTINGS) {
        db.reload_sso_settings().await;
    }
    if should_load_db_object(general, CACHE_SETTINGS) {
        db.reload_cache_settings().await;
    }
    if should_load_db_object(general, SEMANTIC_FILTER_SETTINGS) {
        db.reload_semantic_filter().await;
    }
    if should_load_db_object(general, WEBSEARCH_SETTINGS) {
        db.reload_websearch_interception().await;
    }
    if should_load_db_object(general, CONFIG_OVERRIDES) {
        db.reload_vault_config().await;
        db.reload_cyberark_config().await;
    }
}

// _apply_safe_litellm_settings_overrides_from_db: never gated, so the stored row lands after every other loader
pub(super) async fn apply_safe_overrides(sync: &DbObjectSync, db: &dyn DbObjectStore) {
    let stored = match db.get_config_param(LITELLM_SETTINGS).await {
        Ok(stored) => stored,
        Err(error) => {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_apply_safe_litellm_settings_overrides_from_db - {error}"
            );
            return;
        }
    };
    let Some(value) = stored.filter(|value| !value.is_null()) else {
        return;
    };
    let prepared = settings_mapping(Some(&scrub_remote_modules(
        Section::LitellmSettings,
        &value,
    )));
    let state = sync.overlay.lock().await;
    apply_litellm_settings(&state, prepared).await;
    drop(state);
}

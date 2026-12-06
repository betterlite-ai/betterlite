use std::sync::PoisonError;

use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::audit_events::identity::CallerIdentity;

use super::audit::{AllowedIpAudit, submit_allowed_ip_audit};
use super::error::AllowedIpError;
use super::overlay::ConfigValues;
use super::state::AllowedIpState;
use super::{ALLOWED_IPS, GENERAL_SETTINGS};

// proxy_server.py's get_allowed_ips: general_settings.get("allowed_ips"), null when it is unset
pub fn allowed_ips(state: &AllowedIpState) -> JsonValue {
    let store = state
        .general_settings
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    store.get(ALLOWED_IPS).cloned().unwrap_or(JsonValue::Null)
}

pub async fn add_allowed_ip(
    state: &AllowedIpState,
    ip: &str,
    caller: &CallerIdentity,
) -> Result<(), AllowedIpError> {
    if !state.database_connected {
        return Err(AllowedIpError::Internal);
    }
    {
        let mut store = state
            .general_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = runtime_allowed_ips(&store)?;
        let requested = JsonValue::String(ip.to_owned());
        if current.contains(&requested) {
            return Err(AllowedIpError::Duplicate);
        }
        let mut updated = current;
        updated.push(requested);
        store
            .insert(ALLOWED_IPS, JsonValue::Array(updated))
            .map_err(AllowedIpError::ConfigOwned)?;
    }
    if !state.store_model_in_db {
        return Err(AllowedIpError::StorageDisabled);
    }
    let mut config = state
        .overlay
        .reload_config()
        .await
        .map_err(AllowedIpError::ConfigOverlay)?;
    let (before, after) = append_persisted(&mut config, ip)?;
    state
        .overlay
        .save_config(config)
        .await
        .map_err(AllowedIpError::ConfigOverlay)?;
    submit_audit(state, AuditAction::Updated, &before, &after, caller);
    Ok(())
}

pub async fn delete_allowed_ip(
    state: &AllowedIpState,
    ip: &str,
    caller: &CallerIdentity,
) -> Result<(), AllowedIpError> {
    {
        let mut store = state
            .general_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = runtime_allowed_ips(&store)?;
        let requested = JsonValue::String(ip.to_owned());
        if !current.contains(&requested) {
            return Err(AllowedIpError::NotFound);
        }
        let updated: Vec<JsonValue> = current
            .into_iter()
            .filter(|item| *item != requested)
            .collect();
        store
            .insert(ALLOWED_IPS, JsonValue::Array(updated))
            .map_err(AllowedIpError::ConfigOwned)?;
    }
    let mut config = state
        .overlay
        .reload_config()
        .await
        .map_err(AllowedIpError::ConfigOverlay)?;
    let (before, after) = remove_persisted(&mut config, ip)?;
    state
        .overlay
        .save_config(config)
        .await
        .map_err(AllowedIpError::ConfigOverlay)?;
    submit_audit(state, AuditAction::Deleted, &before, &after, caller);
    Ok(())
}

fn submit_audit(
    state: &AllowedIpState,
    action: AuditAction,
    before: &[JsonValue],
    after: &[JsonValue],
    caller: &CallerIdentity,
) {
    submit_allowed_ip_audit(
        state.audit.as_ref(),
        AllowedIpAudit {
            action,
            before,
            after,
            caller,
        },
    );
}

fn runtime_allowed_ips(store: &SettingsStore) -> Result<Vec<JsonValue>, AllowedIpError> {
    match store.get(ALLOWED_IPS) {
        None | Some(JsonValue::Null) => Ok(Vec::new()),
        Some(JsonValue::Array(items)) => Ok(items.clone()),
        Some(_) => Err(AllowedIpError::Internal),
    }
}

// LiteLLM creates a missing general_settings or allowed_ips container before reading the persisted list
fn general_settings_object(config: &mut ConfigValues) -> Result<&mut JsonMap, AllowedIpError> {
    if matches!(config.get(GENERAL_SETTINGS), None | Some(JsonValue::Null)) {
        drop(config.insert(
            GENERAL_SETTINGS.to_owned(),
            JsonValue::Object(JsonMap::new()),
        ));
    }
    let Some(JsonValue::Object(object)) = config.get_mut(GENERAL_SETTINGS) else {
        return Err(AllowedIpError::Internal);
    };
    Ok(object)
}

fn persisted_allowed_ips(general: &JsonMap) -> Result<Vec<JsonValue>, AllowedIpError> {
    match general.get(ALLOWED_IPS) {
        None | Some(JsonValue::Null) => Ok(Vec::new()),
        Some(JsonValue::Array(items)) => Ok(items.clone()),
        Some(_) => Err(AllowedIpError::Internal),
    }
}

fn append_persisted(
    config: &mut ConfigValues,
    ip: &str,
) -> Result<(Vec<JsonValue>, Vec<JsonValue>), AllowedIpError> {
    let general = general_settings_object(config)?;
    let before = persisted_allowed_ips(general)?;
    let mut after = before.clone();
    let requested = JsonValue::String(ip.to_owned());
    if !after.contains(&requested) {
        after.push(requested);
    }
    general.insert(ALLOWED_IPS.to_owned(), JsonValue::Array(after.clone()));
    Ok((before, after))
}

// list.remove removes only the first equal value, unlike _store_allowed_ips' tuple comprehension
fn remove_persisted(
    config: &mut ConfigValues,
    ip: &str,
) -> Result<(Vec<JsonValue>, Vec<JsonValue>), AllowedIpError> {
    let general = general_settings_object(config)?;
    let before = persisted_allowed_ips(general)?;
    let mut after = before.clone();
    let requested = JsonValue::String(ip.to_owned());
    if let Some(index) = after.iter().position(|item| *item == requested) {
        after.remove(index);
    }
    general.insert(ALLOWED_IPS.to_owned(), JsonValue::Array(after.clone()));
    Ok((before, after))
}

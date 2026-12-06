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

// which side of LiteLLM's edit a route asks for: add appends after a duplicate check, delete filters after a membership check
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeEdit {
    Add,
    Delete,
}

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
    edit_allowed_ip(state, ip, caller, RuntimeEdit::Add).await
}

pub async fn delete_allowed_ip(
    state: &AllowedIpState,
    ip: &str,
    caller: &CallerIdentity,
) -> Result<(), AllowedIpError> {
    edit_allowed_ip(state, ip, caller, RuntimeEdit::Delete).await
}

// add's guards are the source's: a DB before the duplicate check, and storage after the runtime append; delete has neither
async fn edit_allowed_ip(
    state: &AllowedIpState,
    ip: &str,
    caller: &CallerIdentity,
    edit: RuntimeEdit,
) -> Result<(), AllowedIpError> {
    if edit == RuntimeEdit::Add && !state.database_connected {
        return Err(AllowedIpError::Internal);
    }
    edit_runtime(state, ip, edit)?;
    if edit == RuntimeEdit::Add && !state.store_model_in_db {
        return Err(AllowedIpError::StorageDisabled);
    }
    persist_edit(state, ip, caller, edit).await
}

// the runtime assignment itself: add refuses an exact duplicate, delete refuses an absent IP and drops every occurrence
fn edit_runtime(state: &AllowedIpState, ip: &str, edit: RuntimeEdit) -> Result<(), AllowedIpError> {
    let mut store = state
        .general_settings
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let current = runtime_allowed_ips(&store)?;
    let requested = JsonValue::String(ip.to_owned());
    let updated: Vec<JsonValue> = match edit {
        RuntimeEdit::Add => {
            if current.contains(&requested) {
                return Err(AllowedIpError::Duplicate);
            }
            let mut items = current;
            items.push(requested);
            items
        }
        RuntimeEdit::Delete => {
            if !current.contains(&requested) {
                return Err(AllowedIpError::NotFound);
            }
            current
                .into_iter()
                .filter(|item| *item != requested)
                .collect()
        }
    };
    store
        .insert(ALLOWED_IPS, JsonValue::Array(updated))
        .map_err(AllowedIpError::ConfigOwned)
}

// both edits reload the stored config, rewrite the one list and save it before the audit record
async fn persist_edit(
    state: &AllowedIpState,
    ip: &str,
    caller: &CallerIdentity,
    edit: RuntimeEdit,
) -> Result<(), AllowedIpError> {
    let mut config = state
        .overlay
        .reload_config()
        .await
        .map_err(AllowedIpError::ConfigOverlay)?;
    let (before, after) = edit_persisted(&mut config, ip, edit)?;
    state
        .overlay
        .save_config(config)
        .await
        .map_err(AllowedIpError::ConfigOverlay)?;
    let action = match edit {
        RuntimeEdit::Add => AuditAction::Updated,
        RuntimeEdit::Delete => AuditAction::Deleted,
    };
    submit_audit(state, action, &before, &after, caller);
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

// list.remove drops only the first equal value, unlike _store_allowed_ips' tuple comprehension
fn edit_persisted(
    config: &mut ConfigValues,
    ip: &str,
    edit: RuntimeEdit,
) -> Result<(Vec<JsonValue>, Vec<JsonValue>), AllowedIpError> {
    let general = general_settings_object(config)?;
    let before = persisted_allowed_ips(general)?;
    let mut after = before.clone();
    let requested = JsonValue::String(ip.to_owned());
    match edit {
        RuntimeEdit::Add => {
            if !after.contains(&requested) {
                after.push(requested);
            }
        }
        RuntimeEdit::Delete => {
            if let Some(index) = after.iter().position(|item| *item == requested) {
                after.remove(index);
            }
        }
    }
    general.insert(ALLOWED_IPS.to_owned(), JsonValue::Array(after.clone()));
    Ok((before, after))
}

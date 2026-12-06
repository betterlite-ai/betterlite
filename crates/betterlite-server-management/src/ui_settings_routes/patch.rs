use std::collections::BTreeSet;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::sections::team_admin_fields::{
    EDITABLE_FIELDS_SETTING, MEMBER_KEY_BUDGETS_PERMISSION, PROJECTS_PERMISSION,
    SUPPORTED_TEAM_FIELDS,
};
use betterlite_config::ui_settings::{
    ALLOWED_UI_SETTINGS_FIELDS, PTU_COST_ATTRIBUTION_SETTING, USER_BUDGET_TEAM_KEYS_SETTING,
    UiSettingsDict,
};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::caller_identity::{PROXY_ADMIN_ROLE, caller_identity};
use secrecy::SecretString;
use serde::Deserialize;

use crate::ui_settings_state::cache::UI_SETTINGS_CACHE_TTL_SECONDS;
use crate::ui_settings_state::derived::derived_ui_settings;
use crate::ui_settings_state::record::UiSettings;

use super::decode::{allowlisted, decode_stored_row, list_repr, validation_issue};
use super::error::UiSettingsRouteError;
use super::ports::FlagRef;
use super::state::UiSettingsRoutesState;
use super::wire::{UPDATE_MESSAGE, UPDATE_STATUS, UpdateUiSettingsResponse};

const ENTERPRISE_ONLY_UI_SETTINGS: [&str; 1] = ["enable_projects_ui"];

pub struct PatchCaller {
    pub user_role: String,
    pub identity: CallerIdentity,
}

#[derive(Deserialize)]
struct AuditKeyView {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default, rename = "api_key")]
    hashed_api_key: Option<String>,
}

impl PatchCaller {
    pub fn from_principal(principal: &Principal) -> Result<Self, UiSettingsRouteError> {
        let view = caller_identity(principal).map_err(UiSettingsRouteError::Caller)?;
        Ok(Self {
            user_role: view.user_role.unwrap_or_default(),
            identity: audit_identity(principal).map_err(UiSettingsRouteError::Caller)?,
        })
    }
}

// update_ui_settings: guards, derived echo, validation, permissions, merge, persistence, runtime, cache, audit.
pub async fn patch_response(
    state: &UiSettingsRoutesState,
    caller: &PatchCaller,
    body: &UiSettingsDict,
) -> Result<UpdateUiSettingsResponse, UiSettingsRouteError> {
    if caller.user_role != PROXY_ADMIN_ROLE {
        return Err(UiSettingsRouteError::Forbidden);
    }
    let Some(store) = state.store.as_deref() else {
        return Err(UiSettingsRouteError::NoDatabase);
    };
    if !state.config.store_model_in_db() {
        return Err(UiSettingsRouteError::StorageDisabled);
    }
    check_derived_echoes(state, body).await?;
    let record = validate_submission(body)?;
    let settings_dict = record.model_dump_exclude_unset();
    check_enterprise_fields(&settings_dict)?;
    let incoming = allowlisted(&settings_dict);
    let existing = decode_stored_row(store.stored_ui_settings().await?)?;
    let mut merged = existing.clone();
    merged.extend(incoming);
    let payload = serde_json::to_string(&merged)?;
    store.upsert_ui_settings(&payload).await?;
    finish_patch(state, caller, &existing, merged).await
}

async fn check_derived_echoes(
    state: &UiSettingsRoutesState,
    body: &UiSettingsDict,
) -> Result<(), UiSettingsRouteError> {
    let derived = derived_ui_settings(
        &FlagRef(state.ptu.as_ref()),
        &state.config.general_settings(),
    )
    .await;
    let mut conflicts: Vec<String> = Vec::new();
    for (key, value) in body {
        let expected = match key.as_str() {
            PTU_COST_ATTRIBUTION_SETTING => Some(derived.enable_ptu_cost_attribution),
            USER_BUDGET_TEAM_KEYS_SETTING => Some(derived.apply_user_budget_to_team_keys),
            _ => None,
        };
        let Some(expected) = expected else {
            continue;
        };
        if !equals_derived_bool(value, expected) {
            conflicts.push(key.clone());
        }
    }
    if conflicts.is_empty() {
        return Ok(());
    }
    conflicts.sort_unstable();
    Err(UiSettingsRouteError::Derived {
        keys: list_repr(&conflicts),
    })
}

fn validate_submission(body: &UiSettingsDict) -> Result<UiSettings, UiSettingsRouteError> {
    let record = UiSettings::validate(body)
        .map_err(|error| UiSettingsRouteError::Validation(vec![validation_issue(&error)]))?;
    check_team_fields(&record.model_dump())?;
    Ok(record)
}

fn check_team_fields(dumped: &UiSettingsDict) -> Result<(), UiSettingsRouteError> {
    let Some(items) = dumped
        .get(EDITABLE_FIELDS_SETTING)
        .and_then(JsonValue::as_array)
    else {
        return Ok(());
    };
    let supported = supported_team_permissions();
    let mut unsupported: BTreeSet<String> = BTreeSet::new();
    for item in items {
        let Some(name) = item.as_str() else {
            continue;
        };
        if !supported.iter().any(|known| known == name) {
            unsupported.insert(name.to_owned());
        }
    }
    if unsupported.is_empty() {
        return Ok(());
    }
    let unsupported: Vec<String> = unsupported.into_iter().collect();
    let message = format!(
        "{EDITABLE_FIELDS_SETTING} does not support {}. Supported fields: {}.",
        list_repr(&unsupported),
        list_repr(&supported)
    );
    Err(UiSettingsRouteError::TeamFields { message })
}

fn check_enterprise_fields(settings_dict: &UiSettingsDict) -> Result<(), UiSettingsRouteError> {
    let mut blocked: Vec<String> = ENTERPRISE_ONLY_UI_SETTINGS
        .iter()
        .filter(|name| {
            settings_dict.contains_key(**name) && !ALLOWED_UI_SETTINGS_FIELDS.contains(*name)
        })
        .map(|name| (*name).to_owned())
        .collect();
    if blocked.is_empty() {
        return Ok(());
    }
    blocked.sort_unstable();
    Err(UiSettingsRouteError::Enterprise {
        keys: list_repr(&blocked),
    })
}

async fn finish_patch(
    state: &UiSettingsRoutesState,
    caller: &PatchCaller,
    existing: &UiSettingsDict,
    merged: UiSettingsDict,
) -> Result<UpdateUiSettingsResponse, UiSettingsRouteError> {
    state.config.apply_runtime(&merged);
    let sanitized = allowlisted(&merged);
    state
        .cache
        .store(&sanitized, UI_SETTINGS_CACHE_TTL_SECONDS)
        .await;
    state
        .audit
        .schedule_patch(existing, &merged, &caller.identity);
    Ok(UpdateUiSettingsResponse {
        message: UPDATE_MESSAGE,
        status: UPDATE_STATUS,
        settings: merged,
    })
}

fn equals_derived_bool(value: &JsonValue, expected: bool) -> bool {
    match value {
        JsonValue::Bool(flag) => *flag == expected,
        JsonValue::Number(number) => number
            .as_f64()
            .is_some_and(|float| float == if expected { 1.0_f64 } else { 0.0_f64 }),
        JsonValue::Null | JsonValue::String(_) | JsonValue::Array(_) | JsonValue::Object(_) => {
            false
        }
    }
}

fn supported_team_permissions() -> Vec<String> {
    let mut names: Vec<String> = SUPPORTED_TEAM_FIELDS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    names.push(PROJECTS_PERMISSION.to_owned());
    names.push(MEMBER_KEY_BUDGETS_PERMISSION.to_owned());
    names.sort_unstable();
    names
}

fn audit_identity(principal: &Principal) -> Result<CallerIdentity, serde_json::Error> {
    let Some(key) = principal.source_key.0.as_ref() else {
        return Ok(CallerIdentity::default());
    };
    let view: AuditKeyView = serde_json::from_value(serde_json::to_value(key)?)?;
    Ok(CallerIdentity {
        user_id: view.user_id,
        api_key: view.hashed_api_key.map(SecretString::from),
        metadata: None,
        team_metadata: None,
    })
}

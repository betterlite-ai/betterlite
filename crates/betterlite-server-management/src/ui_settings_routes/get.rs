use std::collections::BTreeMap;

use betterlite_config::sections::settings::settings_resolution::FieldSource;
use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::ui_settings::{
    PTU_COST_ATTRIBUTION_SETTING, USER_BUDGET_TEAM_KEYS_SETTING, UiSettingsDict,
};

use crate::ui_settings_state::cache::UI_SETTINGS_CACHE_TTL_SECONDS;
use crate::ui_settings_state::derived::derived_ui_settings;
use crate::ui_settings_state::record::UiSettings;
use crate::ui_settings_state::schema::ui_settings_schema;

use super::decode::{allowlisted, decode_stored_row};
use super::error::UiSettingsRouteError;
use super::ports::FlagRef;
use super::state::UiSettingsRoutesState;
use super::wire::{FIELD_SCHEMA_DESCRIPTION, GetUiSettingsResponse, UiSettingsFieldSchema};

// get_ui_settings: read, sanitize, refresh runtime and cache, overlay general_settings, then derive the response.
pub async fn get_response(
    state: &UiSettingsRoutesState,
) -> Result<GetUiSettingsResponse, UiSettingsRouteError> {
    let sanitized = stored_settings(state).await?;
    let configured = state.config.allowlisted_settings();
    let mut effective = sanitized.clone();
    effective.extend(configured.clone());
    let record = UiSettings::validate(&effective)?;
    let mut values = record.model_dump();
    let derived = derived_ui_settings(
        &FlagRef(state.ptu.as_ref()),
        &state.config.general_settings(),
    )
    .await;
    values.insert(
        PTU_COST_ATTRIBUTION_SETTING.to_owned(),
        JsonValue::Bool(derived.enable_ptu_cost_attribution),
    );
    values.insert(
        USER_BUDGET_TEAM_KEYS_SETTING.to_owned(),
        JsonValue::Bool(derived.apply_user_budget_to_team_keys),
    );
    let source: BTreeMap<String, FieldSource> = values
        .iter()
        .map(|(key, value)| {
            let origin = if configured.contains_key(key) || !sanitized.contains_key(key) {
                state.config.source(key, value, state.ptu.as_ref())
            } else {
                FieldSource::Db
            };
            (key.clone(), origin)
        })
        .collect();
    Ok(GetUiSettingsResponse {
        values,
        field_schema: UiSettingsFieldSchema {
            description: FIELD_SCHEMA_DESCRIPTION,
            properties: ui_settings_schema(),
        },
        source,
    })
}

async fn stored_settings(
    state: &UiSettingsRoutesState,
) -> Result<UiSettingsDict, UiSettingsRouteError> {
    let Some(store) = state.store.as_deref() else {
        return Err(UiSettingsRouteError::NoDatabase);
    };
    let sanitized = allowlisted(&decode_stored_row(store.stored_ui_settings().await?)?);
    state.config.apply_runtime(&sanitized);
    state
        .cache
        .store(&sanitized, UI_SETTINGS_CACHE_TTL_SECONDS)
        .await;
    Ok(sanitized)
}

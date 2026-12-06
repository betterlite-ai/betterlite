use std::collections::BTreeMap;

use betterlite_config::sections::settings::settings_resolution::FieldSource;
use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::ui_settings::{
    PTU_COST_ATTRIBUTION_SETTING, USER_BUDGET_TEAM_KEYS_SETTING, UiSettingsDict,
};

use crate::ui_settings_state::cache::UI_SETTINGS_CACHE_TTL_SECONDS;
use crate::ui_settings_state::derived::derived_ui_settings;
use crate::ui_settings_state::record::UiSettings;

use super::decode::{allowlisted, decode_stored_row};
use super::error::UiSettingsRouteError;
use super::ports::FlagRef;
use super::state::UiSettingsRoutesState;
use super::wire::{GetUiSettingsResponse, field_schema};

// get_ui_settings: read, sanitize, refresh runtime and cache, overlay general_settings, then derive the response.
pub async fn get_response(
    state: &UiSettingsRoutesState,
) -> Result<GetUiSettingsResponse, UiSettingsRouteError> {
    let Some(store) = state.store.as_deref() else {
        return Err(UiSettingsRouteError::NoDatabase);
    };
    let stored = store.stored_ui_settings().await?;
    let sanitized = refresh_stored_row(state, decode_stored_row(stored)?).await;
    let configured = state.config.allowlisted_settings();
    let mut effective = sanitized.clone();
    effective.extend(configured.clone());
    let values = derive_values(state, &effective).await?;
    let source = sources_for(state, &values, &sanitized, &configured);
    Ok(GetUiSettingsResponse {
        values,
        field_schema: field_schema(),
        source,
    })
}

async fn refresh_stored_row(
    state: &UiSettingsRoutesState,
    parsed: UiSettingsDict,
) -> UiSettingsDict {
    let sanitized = allowlisted(&parsed);
    state.config.apply_runtime(&sanitized);
    state
        .cache
        .store(&sanitized, UI_SETTINGS_CACHE_TTL_SECONDS)
        .await;
    sanitized
}

async fn derive_values(
    state: &UiSettingsRoutesState,
    effective: &UiSettingsDict,
) -> Result<UiSettingsDict, UiSettingsRouteError> {
    let record = UiSettings::validate(effective)?;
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
    Ok(values)
}

fn sources_for(
    state: &UiSettingsRoutesState,
    values: &UiSettingsDict,
    sanitized: &UiSettingsDict,
    configured: &UiSettingsDict,
) -> BTreeMap<String, FieldSource> {
    let mut source = BTreeMap::new();
    for (key, value) in values {
        let origin = if configured.contains_key(key) || !sanitized.contains_key(key) {
            state.config.source(key, value, state.ptu.as_ref())
        } else {
            FieldSource::Db
        };
        source.insert(key.clone(), origin);
    }
    source
}

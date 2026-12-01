use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::alert_settings::types::SlackAlertingArgs;
use betterlite_config::sections::settings::settings_resolution::source_for;
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{FieldSource, JsonValue, SettingsStore};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;

use self::args::{ALLOWED_ARGS, AlertingArg};
use super::error::AdminSettingsError;
use super::{AdminSettingsState, Auth, caller};
use crate::caller_identity::caller_identity;
use crate::config_fields::ports::object_entries;
use crate::config_fields::records::{ConfigList, GENERAL_SETTINGS};
use crate::management_guards::caller::caller_has_admin_view;

mod args;

// GET /alerting/settings: slack_alerting first, then every SlackAlertingArgs field LiteLLM's allowed table names
pub(super) async fn alerting_settings(
    State(state): State<AdminSettingsState>,
    auth: Auth,
) -> Result<Json<Vec<ConfigList>>, AdminSettingsError> {
    let context = caller(auth)?;
    let Some(database) = state.database.as_deref() else {
        return Err(AdminSettingsError::BadRequest {
            detail: CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
        });
    };
    refuse_without_admin_view(&context.principal)?;
    let stored = database.config_param(GENERAL_SETTINGS).await?;
    let row = object_entries(stored.as_ref())?;
    let live = state.alerting.current_alerting_args();
    Ok(Json(alerting_fields(
        &state.config.general_settings,
        &row,
        &live,
    )))
}

fn refuse_without_admin_view(principal: &Principal) -> Result<(), AdminSettingsError> {
    if caller_has_admin_view(principal) {
        return Ok(());
    }
    let role = caller_identity(principal)
        .ok()
        .and_then(|identity| identity.user_role)
        .unwrap_or_else(|| String::from("None"));
    Err(AdminSettingsError::BadRequest {
        detail: format!(
            "{}, your role={role}",
            CommonProxyErrors::NotAllowedAccess.as_str()
        ),
    })
}

fn alerting_fields(
    store: &SettingsStore,
    row: &BTreeMap<String, JsonValue>,
    live: &SlackAlertingArgs,
) -> Vec<ConfigList> {
    let stored_args = alerting_args_row(row);
    let defaults = SlackAlertingArgs::default();
    let mut fields = vec![slack_alerting_entry(store, row)];
    for spec in &ALLOWED_ARGS {
        let field_default = spec.arg.value(&defaults);
        let source = nested_setting_source(
            store,
            &stored_args,
            "alerting_args",
            spec.name,
            &field_default,
        );
        fields.push(ConfigList {
            field_name: spec.name.to_owned(),
            field_type: spec.field_type,
            field_description: spec.description,
            field_value: spec.arg.value(live),
            stored_in_db: Some(stored_args.contains_key(spec.name)),
            field_default_value: field_default,
            premium_field: spec.arg == AlertingArg::RegionOutageAlertTtl,
            nested_fields: None,
            field_options: None,
            field_tab: None,
            source,
            editable: true,
        });
    }
    fields
}

fn slack_alerting_entry(store: &SettingsStore, row: &BTreeMap<String, JsonValue>) -> ConfigList {
    ConfigList {
        field_name: String::from("slack_alerting"),
        field_type: "Boolean",
        field_description: "Enable slack alerting for monitoring proxy in production: llm outages, budgets, spend tracking failures.",
        field_value: JsonValue::Bool(slack_enabled(store)),
        stored_in_db: Some(row.get("alerting").is_some_and(|value| !value.is_null())),
        field_default_value: JsonValue::Null,
        premium_field: false,
        nested_fields: None,
        field_options: None,
        field_tab: None,
        source: source_for(store, "alerting", &JsonValue::Null),
        editable: true,
    }
}

fn slack_enabled(store: &SettingsStore) -> bool {
    let Some(JsonValue::Array(entries)) = store.get("alerting") else {
        return false;
    };
    entries.iter().any(|entry| entry.as_str() == Some("slack"))
}

// dict(alerting_args) only when the stored value is a mapping; every other shape is the empty dict
fn alerting_args_row(row: &BTreeMap<String, JsonValue>) -> BTreeMap<String, JsonValue> {
    match row.get("alerting_args") {
        Some(JsonValue::Object(entries)) => entries
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        Some(
            JsonValue::Array(_)
            | JsonValue::Bool(_)
            | JsonValue::Null
            | JsonValue::Number(_)
            | JsonValue::String(_),
        )
        | None => BTreeMap::new(),
    }
}

// litellm's _nested_setting_source: the file's mapping first, the file owning the parent second, the row third
fn nested_setting_source(
    store: &SettingsStore,
    db_values: &BTreeMap<String, JsonValue>,
    parent_key: &str,
    field_name: &str,
    field_default: &JsonValue,
) -> FieldSource {
    let unset_source = if field_default.is_null() {
        FieldSource::Unset
    } else {
        FieldSource::Default
    };
    let parent = store.resolution(parent_key);
    if matches!(
        parent,
        Resolution::Config(JsonValue::Object(entries)) if entries.contains_key(field_name)
    ) {
        return FieldSource::Config;
    }
    if parent.source() == FieldSource::Config {
        return unset_source;
    }
    if db_values.contains_key(field_name) {
        return FieldSource::Db;
    }
    unset_source
}

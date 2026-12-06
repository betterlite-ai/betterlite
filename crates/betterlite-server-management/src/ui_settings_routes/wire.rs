use std::collections::BTreeMap;

use betterlite_config::sections::settings::settings_resolution::FieldSource;
use betterlite_config::ui_settings::UiSettingsDict;
use serde::Serialize;

use crate::ui_settings_state::schema::{UiSettingsSchema, ui_settings_schema};

pub const FIELD_SCHEMA_DESCRIPTION: &str = "Configuration for UI-specific flags";
pub const UPDATE_MESSAGE: &str = "UI settings updated successfully";
pub const UPDATE_STATUS: &str = "success";

#[derive(Serialize)]
pub struct UiSettingsFieldSchema {
    pub description: &'static str,
    pub properties: UiSettingsSchema,
}

#[derive(Serialize)]
pub struct GetUiSettingsResponse {
    pub values: UiSettingsDict,
    pub field_schema: UiSettingsFieldSchema,
    pub source: BTreeMap<String, FieldSource>,
}

#[derive(Serialize)]
pub struct UpdateUiSettingsResponse {
    pub message: &'static str,
    pub status: &'static str,
    pub settings: UiSettingsDict,
}

#[must_use]
pub fn field_schema() -> UiSettingsFieldSchema {
    UiSettingsFieldSchema {
        description: FIELD_SCHEMA_DESCRIPTION,
        properties: ui_settings_schema(),
    }
}

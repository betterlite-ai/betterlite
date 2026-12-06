use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct Input {
    pub(super) calls: Vec<Call>,
}

#[derive(Deserialize)]
pub(super) struct Call {
    pub(super) request: CallKind,
    #[serde(default)]
    pub(super) body: JsonValue,
    #[serde(default)]
    pub(super) database: bool,
    #[serde(default)]
    pub(super) store_model_in_db: bool,
    #[serde(default)]
    pub(super) reload_error: Option<ReloadError>,
    #[serde(default)]
    pub(super) sso_settings: JsonValue,
    #[serde(default)]
    pub(super) environment_variables: JsonValue,
    #[serde(default)]
    pub(super) environment: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum CallKind {
    Get,
    Patch,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReloadError {
    DatabaseUnavailable,
    Other,
}

use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    Get,
    Update,
    Upload,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) operation: Operation,
    #[serde(default)]
    pub(crate) config: BTreeMap<String, JsonValue>,
    #[serde(default)]
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) store_model_in_db: bool,
    #[serde(default)]
    pub(crate) role: String,
    #[serde(default)]
    pub(crate) body: BTreeMap<String, JsonValue>,
    #[serde(default)]
    pub(crate) filename: Option<String>,
    #[serde(default)]
    pub(crate) content_size: usize,
    #[serde(default)]
    pub(crate) content_byte: u8,
}

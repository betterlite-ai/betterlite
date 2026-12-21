use std::collections::BTreeMap;

use serde::Deserialize;

use super::{GeneralSettings, LiteLlmSettings};
use crate::loader::ConfigError;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PolicyInput {
    pub general_settings: GeneralSettings,
    pub litellm_settings: LiteLlmSettings,
    pub environment: BTreeMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SpendStorageError {
    #[error("invalid spend storage policy: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Config(#[from] ConfigError),
}

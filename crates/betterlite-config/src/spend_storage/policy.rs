use std::collections::BTreeMap;

use serde::Deserialize;

use super::retention::RetentionView;
use super::{GeneralSettings, LiteLlmSettings, Raw, Settings};
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

pub fn load_spend_storage_policy<L>(source: &str, lookup: &L) -> Result<Settings, ConfigError>
where
    L: EnvironmentLookup,
{
    let (raw, _ignored) = <Raw as Section>::parse(source)?;
    Section::convert(raw, lookup)
}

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

pub fn decode_spend_storage_policy(bytes: &[u8]) -> Result<Settings, SpendStorageError> {
    let input: PolicyInput = serde_json::from_slice(bytes)?;
    let view: RetentionView = serde_json::from_slice(bytes)?;
    let raw = Raw {
        general_settings: input.general_settings,
        litellm_settings: input.litellm_settings,
        retention: view.general_settings,
    };
    Ok(Section::convert(raw, &input.environment)?)
}

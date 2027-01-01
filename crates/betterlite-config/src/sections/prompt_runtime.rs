use betterlite_models::decisions::Json;
use serde::Deserialize;
use std::collections::BTreeMap;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const DIRECTORY_PATH: &str = "litellm_settings.global_prompt_directory";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    pub litellm_settings: RawSettings,
    #[serde(default)]
    pub model_list: Vec<Deployment>,
}

// The boot router consumes the original deployment fields. Validate their shape here without a second copy in Settings.
#[derive(Debug, Default, Deserialize)]
pub struct Deployment {
    #[serde(default)]
    pub litellm_params: PromptDefaults,
}

#[derive(Debug, Default, Deserialize)]
pub struct PromptDefaults {
    pub prompt_id: Option<String>,
    pub prompt_variables: Option<BTreeMap<String, Json>>,
    pub prompt_label: Option<String>,
    pub prompt_version: Option<i64>,
    pub litellm_system_prompt: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct RawSettings {
    pub global_prompt_directory: Option<String>,
}

// dotprompt reads no environment variable for the directory, so unset stays None and never means the working directory
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Settings {
    pub global_prompt_directory: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let Some(directory) = self.litellm_settings.global_prompt_directory else {
            return Ok(Settings::default());
        };
        let resolved = resolve_string(directory, DIRECTORY_PATH, lookup)?;
        Ok(Settings {
            global_prompt_directory: Some(resolved),
        })
    }
}

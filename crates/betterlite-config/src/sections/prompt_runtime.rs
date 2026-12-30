use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const DIRECTORY_PATH: &str = "litellm_settings.global_prompt_directory";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    global_prompt_directory: Option<String>,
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

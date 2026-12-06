use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

// LiteLLM assigns litellm_settings.public_model_groups to litellm.public_model_groups as written
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    public_model_groups: Option<Vec<String>>,
}

// None is LiteLLM's pinned default; an explicit empty list is kept as the caller wrote it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub public_model_groups: Option<Vec<String>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // LiteLLM resolves os.environ/ only in mapping values, so a list entry stays the literal text
        Ok(Settings {
            public_model_groups: self.litellm_settings.public_model_groups,
        })
    }
}

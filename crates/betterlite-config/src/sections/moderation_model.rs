use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(default, rename = "moderation_model")]
    moderation: Option<String>,
    #[serde(default, rename = "completion_model")]
    completion: Option<String>,
    #[serde(default, rename = "image_generation_model")]
    image_generation: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub moderation_model: Option<String>,
    pub completion_model: Option<String>,
    pub image_generation_model: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            moderation_model: self.general_settings.moderation,
            completion_model: self.general_settings.completion,
            image_generation_model: self.general_settings.image_generation,
        })
    }
}

mod tests;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: Settings,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Settings {
    pub skill_search_embedding_model: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let model = self.litellm_settings.skill_search_embedding_model;
        Ok(Settings {
            skill_search_embedding_model: model
                .map(|value| {
                    resolve_string(
                        value,
                        "litellm_settings.skill_search_embedding_model",
                        lookup,
                    )
                })
                .transpose()?,
        })
    }
}

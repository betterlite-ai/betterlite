mod tests;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

// The two settings the model group routes read: litellm.public_model_groups and general_settings.infer_model_from_keys.
#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLitellm,
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, serde::Deserialize)]
struct RawLitellm {
    public_model_groups: Option<Vec<String>>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct RawGeneral {
    infer_model_from_keys: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub public_model_groups: Option<Vec<String>>,
    pub infer_model_from_keys: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            public_model_groups: self.litellm_settings.public_model_groups,
            infer_model_from_keys: self.general_settings.infer_model_from_keys.unwrap_or(false),
        })
    }
}

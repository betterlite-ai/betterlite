use betterlite_models::decisions::Json;
use serde::Deserialize;

use crate::api::provider_settings_list::{SettingsList, set_settings_list};
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

pub const FINETUNE_SETTINGS: SettingsList = SettingsList {
    key: "finetune_settings",
    global: "fine_tuning_config",
    kind: "fine_tuning",
};

// top-level finetune_settings, kept as written so every lookup sees the provider order
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    pub finetune_settings: Option<Json>,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub finetune_settings: Option<Vec<Json>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let raw = self.finetune_settings.as_ref();
        let finetune_settings = set_settings_list(None, raw, FINETUNE_SETTINGS, lookup)
            .map_err(|error| error.into_config(FINETUNE_SETTINGS, raw))?;
        Ok(Settings { finetune_settings })
    }
}

use betterlite_models::decisions::Json;
use serde::Deserialize;

use crate::api::provider_settings_list::{
    SettingsList, SettingsListError, provider_settings, set_settings_list,
};
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

pub const FILES_SETTINGS: SettingsList = SettingsList {
    key: "files_settings",
    global: "files_settings",
    kind: "files",
};

// top-level files_settings, kept as written so every lookup sees the provider order
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    files_settings: Option<Json>,
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    #[serde(rename = "enable_loadbalancing_on_batch_endpoints")]
    batch_loadbalancing: Option<JsonValue>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub files_settings: Option<Vec<Json>>,
    pub batch_loadbalancing: bool,
}

impl Section for Raw {
    type Settings = Settings;

    // the legacy batch load balancing is tested with `is True`, so only the literal JSON true turns it on
    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let raw = self.files_settings.as_ref();
        let files_settings = set_settings_list(None, raw, FILES_SETTINGS, lookup)
            .map_err(|error| error.into_config(FILES_SETTINGS, raw))?;
        Ok(Settings {
            files_settings,
            batch_loadbalancing: matches!(
                self.litellm_settings.batch_loadbalancing,
                Some(JsonValue::Bool(true))
            ),
        })
    }
}

// get_files_provider_config: Vertex AI never reads the list, every other provider needs it set
pub fn get_files_provider_config(
    current: Option<&[Json]>,
    provider: &str,
) -> Result<Option<Json>, SettingsListError> {
    if provider == "vertex_ai" {
        return Ok(None);
    }
    provider_settings(current, provider, FILES_SETTINGS)
}

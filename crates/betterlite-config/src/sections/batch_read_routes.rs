mod tests;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::batch_create_route::loadbalancing_flag;
use crate::sections::settings::JsonValue;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    #[serde(default, rename = "enable_loadbalancing_on_batch_endpoints")]
    loadbalancing: JsonValue,
}

// litellm.enable_loadbalancing_on_batch_endpoints defaults to None; retrieve_batch takes the router only when it is True
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub loadbalancing: Option<bool>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            loadbalancing: loadbalancing_flag(self.litellm_settings.loadbalancing, lookup)?,
        })
    }
}

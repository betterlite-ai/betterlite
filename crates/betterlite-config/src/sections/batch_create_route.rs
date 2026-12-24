mod tests;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    // create_batch reads `litellm.enable_loadbalancing_on_batch_endpoints is True`, so any other shape leaves it off
    #[serde(default, rename = "enable_loadbalancing_on_batch_endpoints")]
    loadbalancing: JsonValue,
}

// the deprecated router branch of create_batch, taken only for a true value
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub batch_loadbalancing: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let batch_loadbalancing = match self.litellm_settings.loadbalancing {
            JsonValue::Bool(enabled) => enabled,
            // the proxy resolves an os.environ/ reference before the setting is read; an unset variable leaves it off
            JsonValue::String(text) => match text
                .strip_prefix("os.environ/")
                .and_then(|name| Some((name, lookup.lookup(name)?)))
            {
                Some((name, value)) => betterlite_env::flag(name, &value)?.unwrap_or(false),
                None => false,
            },
            JsonValue::Null | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_) => {
                false
            }
        };
        Ok(Settings {
            batch_loadbalancing,
        })
    }
}

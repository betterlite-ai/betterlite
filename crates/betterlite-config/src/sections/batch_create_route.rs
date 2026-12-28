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
        let flag = loadbalancing_flag(self.litellm_settings.loadbalancing, lookup)?;
        Ok(Settings {
            batch_loadbalancing: flag == Some(true),
        })
    }
}

// litellm.enable_loadbalancing_on_batch_endpoints as the batch routes read it: a bool, or the bool an os.environ/ reference names
pub(crate) fn loadbalancing_flag<L>(
    value: JsonValue,
    lookup: &L,
) -> Result<Option<bool>, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        JsonValue::Bool(enabled) => Ok(Some(enabled)),
        // the proxy resolves an os.environ/ reference before the setting is read; an unset variable leaves it unset
        JsonValue::String(text) => match text
            .strip_prefix("os.environ/")
            .and_then(|name| Some((name, lookup.lookup(name)?)))
        {
            Some((name, found)) => Ok(betterlite_env::flag(name, &found)?),
            None => Ok(None),
        },
        JsonValue::Null | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_) => {
            Ok(None)
        }
    }
}

mod tests;

use betterlite_secret_managers::secret_lookup::text_to_bool;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(default)]
    pub general_settings: General,
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct General {
    #[serde(default, rename = "enable_openai_websocket_passthrough")]
    pub enable_websocket_passthrough: JsonValue,
}

#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub enable_websocket_passthrough: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // strings use str_to_bool; every other value is on only for the YAML boolean true
        Ok(Settings {
            enable_websocket_passthrough: match self.general_settings.enable_websocket_passthrough {
                JsonValue::Bool(flag) => flag,
                JsonValue::String(text) => text_to_bool(&text) == Some(true),
                JsonValue::Null
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_) => false,
            },
        })
    }
}

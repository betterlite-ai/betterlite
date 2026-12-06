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
    #[serde(default)]
    pub enable_openai_websocket_passthrough: JsonValue,
}

#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub enable_openai_websocket_passthrough: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // LiteLLM reads the switch with get_secret_bool semantics: strings go through the true/false
        // text conversion, everything else is on only when it is the YAML boolean true
        Ok(Settings {
            enable_openai_websocket_passthrough: match self
                .general_settings
                .enable_openai_websocket_passthrough
            {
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

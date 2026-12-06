mod tests;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

const INFER_MODEL_FROM_KEYS_PATH: &str = "general_settings.infer_model_from_keys";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    infer_model_from_keys: Option<RawSetting>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSetting {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

// the flag model_info_v1 hands to the complete model list: only a real true adds the provider catalogue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub infer_model_from_keys: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            infer_model_from_keys: infer_model_from_keys(
                self.general_settings.infer_model_from_keys,
                lookup,
            )?,
        })
    }
}

// LiteLLM reads the setting with `if infer_model_from_keys:`, so only the YAML boolean true turns it on; an os.environ/ reference is read as the flag it names and any other scalar is rejected.
fn infer_model_from_keys<L>(value: Option<RawSetting>, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(value) = value else {
        return Ok(false);
    };
    match value {
        RawSetting::Boolean(enabled) => Ok(enabled),
        RawSetting::Text(text) => {
            let Some(name) = text.strip_prefix("os.environ/").map(str::to_owned) else {
                return Err(ConfigError::InvalidScalar {
                    path: INFER_MODEL_FROM_KEYS_PATH.to_owned(),
                    value: false,
                });
            };
            let resolved = resolve_string(text, INFER_MODEL_FROM_KEYS_PATH, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
        }
        RawSetting::Other(_) => Err(ConfigError::InvalidScalar {
            path: INFER_MODEL_FROM_KEYS_PATH.to_owned(),
            value: false,
        }),
    }
}

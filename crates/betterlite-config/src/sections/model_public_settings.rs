use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const STORE_MODEL_IN_DB_ENV: &str = "STORE_MODEL_IN_DB";
const STORE_MODEL_IN_DB_PATH: &str = "general_settings.store_model_in_db";

// LiteLLM assigns litellm_settings.public_model_groups to litellm.public_model_groups as written
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    public_model_groups: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    store_model_in_db: Option<RawSetting>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSetting {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

// None is LiteLLM's pinned default; an explicit empty list is kept as the caller wrote it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub public_model_groups: Option<Vec<String>>,
    pub store_model_in_db: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // LiteLLM resolves os.environ/ only in mapping values, so a list entry stays the literal text
        Ok(Settings {
            public_model_groups: self.litellm_settings.public_model_groups,
            store_model_in_db: store_model_in_db(self.general_settings.store_model_in_db, lookup)?,
        })
    }
}

// The proxy turns the flag on for a literal true, and the STORE_MODEL_IN_DB env var can turn it on too.
fn store_model_in_db<L>(value: Option<RawSetting>, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let env_text = lookup.lookup(STORE_MODEL_IN_DB_ENV).unwrap_or_default();
    if betterlite_env::flag(STORE_MODEL_IN_DB_ENV, &env_text)?.unwrap_or(false) {
        return Ok(true);
    }
    match value {
        Some(RawSetting::Boolean(enabled)) => Ok(enabled),
        Some(RawSetting::Text(text)) => {
            let Some(variable) = text.strip_prefix("os.environ/").map(str::to_owned) else {
                return Ok(false);
            };
            let resolved = resolve_string(text, STORE_MODEL_IN_DB_PATH, lookup)?;
            Ok(betterlite_env::flag(&variable, &resolved)?.unwrap_or(false))
        }
        None | Some(RawSetting::Other(_)) => Ok(false),
    }
}

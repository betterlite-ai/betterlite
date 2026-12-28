use betterlite_env::{flag, number};
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

// LiteLLM reads these at import time from constants.py
const ENABLED_VARIABLE: &str = "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED";
const INTERVAL_VARIABLE: &str = "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_INTERVAL_SECONDS";
const BATCH_SIZE_VARIABLE: &str = "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_BATCH_SIZE";
pub const DEFAULT_INTERVAL_SECONDS: i64 = 86400;
pub const DEFAULT_BATCH_SIZE: i64 = 1000;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    // the cleanup job reads environment variables LiteLLM reads at import, so this section owns no YAML key
    #[serde(skip)]
    _no_yaml_keys: (),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub interval_seconds: i64,
    pub batch_size: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_seconds: DEFAULT_INTERVAL_SECONDS,
            batch_size: DEFAULT_BATCH_SIZE,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            // docs/compatibility.md: the shared env parser reads true/false, 1/0 and yes/no/on/off, and other text stops startup
            enabled: match lookup.lookup(ENABLED_VARIABLE) {
                Some(value) => flag(ENABLED_VARIABLE, &value)?.unwrap_or(false),
                None => false,
            },
            interval_seconds: integer(lookup, INTERVAL_VARIABLE, DEFAULT_INTERVAL_SECONDS)?,
            batch_size: integer(lookup, BATCH_SIZE_VARIABLE, DEFAULT_BATCH_SIZE)?,
        })
    }
}

// docs/compatibility.md: an empty variable counts as unset, and text that is not an integer stops startup
fn integer<L>(lookup: &L, name: &str, default: i64) -> Result<i64, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(raw) = lookup.lookup(name) else {
        return Ok(default);
    };
    Ok(number::<i64>(name, &raw)?.unwrap_or(default))
}

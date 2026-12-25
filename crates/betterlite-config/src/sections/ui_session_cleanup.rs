use betterlite_env::number;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

// LiteLLM reads this at import time: int(os.getenv("LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_BATCH_SIZE", 1000))
const BATCH_SIZE_VARIABLE: &str = "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_BATCH_SIZE";
pub const DEFAULT_BATCH_SIZE: i64 = 1000;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    // the cleanup batch size is an environment variable LiteLLM reads at import, so this section owns no YAML key
    #[serde(skip)]
    _no_yaml_keys: (),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settings {
    pub batch_size: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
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
        let Some(raw) = lookup.lookup(BATCH_SIZE_VARIABLE) else {
            return Ok(Settings::default());
        };
        let Some(batch_size) = number::<i64>(BATCH_SIZE_VARIABLE, &raw)? else {
            return Ok(Settings::default());
        };
        Ok(Settings { batch_size })
    }
}

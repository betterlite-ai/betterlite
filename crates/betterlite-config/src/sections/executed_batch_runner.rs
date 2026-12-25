use betterlite_env::number;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

// LiteLLM reads this at import time: LITELLM_EXECUTED_BATCH_CONCURRENCY = max(1, int(os.getenv(..., "4")))
const CONCURRENCY_VARIABLE: &str = "LITELLM_EXECUTED_BATCH_CONCURRENCY";
pub const DEFAULT_CONCURRENCY: i64 = 4;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    // the executor's concurrency is an environment variable LiteLLM reads at import, so this section owns no YAML key
    #[serde(skip)]
    _no_yaml_keys: (),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settings {
    pub concurrency: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            concurrency: usize::try_from(DEFAULT_CONCURRENCY).unwrap_or(usize::MAX),
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let Some(raw) = lookup.lookup(CONCURRENCY_VARIABLE) else {
            return Ok(Settings::default());
        };
        let Some(parsed) = number::<i64>(CONCURRENCY_VARIABLE, &raw)? else {
            return Ok(Settings::default());
        };
        let concurrency = usize::try_from(parsed.max(1)).unwrap_or(usize::MAX);
        Ok(Settings { concurrency })
    }
}

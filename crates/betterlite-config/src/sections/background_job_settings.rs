mod tests;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

const MIN_TIME_PATH: &str = "general_settings.proxy_budget_rescheduler_min_time";
const MAX_TIME_PATH: &str = "general_settings.proxy_budget_rescheduler_max_time";
const BATCH_WRITE_PATH: &str = "general_settings.proxy_batch_write_at";
const DISABLE_RESET_PATH: &str = "general_settings.disable_reset_budget";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(rename = "proxy_budget_rescheduler_min_time")]
    min_time: Option<RawInteger>,
    #[serde(rename = "proxy_budget_rescheduler_max_time")]
    max_time: Option<RawInteger>,
    #[serde(rename = "proxy_batch_write_at")]
    batch_write_at: Option<RawInteger>,
    disable_reset_budget: Option<RawFlag>,
}

// a value that is not an integer reads as Other, so the conversion can name its path
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawInteger {
    Integer(i64),
    Other(IgnoredAny),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Other(IgnoredAny),
}

// the values the background jobs resolve at startup; absent or null leaves the env and default to startup
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    // ast-grep-ignore: no-long-names
    pub proxy_budget_rescheduler_min_time: Option<i64>,
    // ast-grep-ignore: no-long-names
    pub proxy_budget_rescheduler_max_time: Option<i64>,
    pub proxy_batch_write_at: Option<i64>,
    pub disable_reset_budget: Option<bool>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let general = self.general_settings;
        let disable_reset_budget = match general.disable_reset_budget {
            None => None,
            Some(RawFlag::Boolean(enabled)) => Some(enabled),
            Some(RawFlag::Other(_)) => {
                return Err(ConfigError::InvalidScalar {
                    path: DISABLE_RESET_PATH.to_owned(),
                    value: false,
                });
            }
        };
        Ok(Settings {
            // ast-grep-ignore: no-long-names
            proxy_budget_rescheduler_min_time: integer(general.min_time, MIN_TIME_PATH)?,
            // ast-grep-ignore: no-long-names
            proxy_budget_rescheduler_max_time: integer(general.max_time, MAX_TIME_PATH)?,
            proxy_batch_write_at: integer(general.batch_write_at, BATCH_WRITE_PATH)?,
            disable_reset_budget,
        })
    }
}

// LiteLLM reads these as ints, so a string, float or list is refused where the file enters
fn integer(value: Option<RawInteger>, path: &str) -> Result<Option<i64>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawInteger::Integer(seconds)) => Ok(Some(seconds)),
        Some(RawInteger::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

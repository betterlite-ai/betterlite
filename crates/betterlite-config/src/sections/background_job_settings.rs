mod tests;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::sections::settings::JsonValue;

const ENV_MARKER: &str = "os.environ/";
const MIN_TIME_PATH: &str = "general_settings.proxy_budget_rescheduler_min_time";
const MAX_TIME_PATH: &str = "general_settings.proxy_budget_rescheduler_max_time";
const BATCH_WRITE_PATH: &str = "general_settings.proxy_batch_write_at";
const DISABLE_RESET_PATH: &str = "general_settings.disable_reset_budget";
const DISABLE_REFRESH_PATH: &str = "general_settings.disable_model_info_refresh";
const SPEND_REPORT_PATH: &str = "general_settings.spend_report_frequency";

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
    disable_model_info_refresh: Option<RawFlag>,
    spend_report_frequency: Option<RawText>,
    #[serde(rename = "proxy_config_reload_interval_seconds")]
    reload_interval: Option<JsonValue>,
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
    Text(String),
    Other(IgnoredAny),
}

// LiteLLM checks the frequency text only when the spend report jobs start, so only a non-string is refused here
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawText {
    Text(String),
    Other(IgnoredAny),
}

// the values the background jobs resolve at startup; absent or null leaves the env and default to startup
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    // ast-grep-ignore: no-long-names
    pub proxy_budget_rescheduler_min_time: Option<i64>,
    // ast-grep-ignore: no-long-names
    pub proxy_budget_rescheduler_max_time: Option<i64>,
    pub proxy_batch_write_at: Option<i64>,
    pub disable_reset_budget: Option<bool>,
    pub disable_model_info_refresh: Option<bool>,
    pub spend_report_frequency: Option<String>,
    // ast-grep-ignore: no-long-names
    pub proxy_config_reload_interval_seconds: Option<JsonValue>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let general = self.general_settings;
        // LiteLLM keeps the frequency text and parses it only when the spend report jobs start
        let spend_report_frequency = match general.spend_report_frequency {
            None => None,
            Some(RawText::Text(configured)) => {
                Some(resolve_string(configured, SPEND_REPORT_PATH, lookup)?)
            }
            Some(RawText::Other(_)) => {
                return Err(ConfigError::InvalidScalar {
                    path: SPEND_REPORT_PATH.to_owned(),
                    value: false,
                });
            }
        };
        Ok(Settings {
            // ast-grep-ignore: no-long-names
            proxy_budget_rescheduler_min_time: integer(general.min_time.as_ref(), MIN_TIME_PATH)?,
            // ast-grep-ignore: no-long-names
            proxy_budget_rescheduler_max_time: integer(general.max_time.as_ref(), MAX_TIME_PATH)?,
            proxy_batch_write_at: integer(general.batch_write_at.as_ref(), BATCH_WRITE_PATH)?,
            disable_reset_budget: flag(general.disable_reset_budget, DISABLE_RESET_PATH, lookup)?,
            disable_model_info_refresh: flag(
                general.disable_model_info_refresh,
                DISABLE_REFRESH_PATH,
                lookup,
            )?,
            spend_report_frequency,
            // LiteLLM accepts any value here, and reloads.rs warns and falls back to 30 seconds
            // ast-grep-ignore: no-long-names
            proxy_config_reload_interval_seconds: general.reload_interval,
        })
    }
}

// LiteLLM resolves an os.environ/ reference before the switch reads the flag, and the shared parser reads its text
fn flag<L>(value: Option<RawFlag>, path: &str, lookup: &L) -> Result<Option<bool>, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(None),
        Some(RawFlag::Boolean(enabled)) => Ok(Some(enabled)),
        Some(RawFlag::Text(reference)) => {
            let Some(name) = reference.strip_prefix(ENV_MARKER).map(str::to_owned) else {
                return Err(ConfigError::InvalidScalar {
                    path: path.to_owned(),
                    value: false,
                });
            };
            let resolved = resolve_string(reference, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?)
        }
        Some(RawFlag::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

// LiteLLM reads these as ints, so a string, float or list is refused where the file enters
fn integer(value: Option<&RawInteger>, path: &str) -> Result<Option<i64>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawInteger::Integer(seconds)) => Ok(Some(*seconds)),
        Some(RawInteger::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

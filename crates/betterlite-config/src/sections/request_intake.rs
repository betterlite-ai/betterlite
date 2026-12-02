use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{resolve_number, resolve_string};
use crate::sections::Section;

#[path = "request_intake/tests.rs"]
mod tests;

const FORWARD_PATH: &str = "general_settings.forward_llm_provider_auth_headers";
const MODULE_FORWARD_PATH: &str = "litellm_settings.forward_llm_provider_auth_headers";
const KEY_HEADER_PATH: &str = "general_settings.litellm_key_header_name";
const MAX_PARALLEL_PATH: &str = "general_settings.global_max_parallel_requests";
const FORWARDED_FOR_PATH: &str = "general_settings.use_x_forwarded_for";
const OVERWRITE_USER_PATH: &str = "litellm_settings.overwrite_user_with_key_hash";
const TURN_OFF_LOGGING_PATH: &str = "litellm_settings.turn_off_message_logging";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
    #[serde(default)]
    litellm_settings: RawLitellm,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    forward_llm_provider_auth_headers: Option<RawFlag>,
    litellm_key_header_name: Option<RawText>,
    global_max_parallel_requests: Option<RawNumber>,
    use_x_forwarded_for: Option<RawFlag>,
}

#[derive(Debug, Default, Deserialize)]
struct RawLitellm {
    forward_llm_provider_auth_headers: Option<RawFlag>,
    overwrite_user_with_key_hash: Option<RawFlag>,
    turn_off_message_logging: Option<RawFlag>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawText {
    Text(String),
    Other(IgnoredAny),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub forwarding: ForwardingSettings,
    pub logging: LoggingSettings,
    pub litellm_key_header_name: Option<String>,
    pub global_max_parallel_requests: Option<i64>,
    pub use_x_forwarded_for: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForwardingSettings {
    pub general: bool,
    pub module: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoggingSettings {
    pub overwrite_user_with_key_hash: bool,
    pub turn_off_message_logging: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let general = self.general_settings;
        let litellm = self.litellm_settings;
        Ok(Settings {
            forwarding: ForwardingSettings {
                general: flag(
                    general.forward_llm_provider_auth_headers,
                    FORWARD_PATH,
                    lookup,
                )?,
                module: flag(
                    litellm.forward_llm_provider_auth_headers,
                    MODULE_FORWARD_PATH,
                    lookup,
                )?,
            },
            logging: LoggingSettings {
                overwrite_user_with_key_hash: flag(
                    litellm.overwrite_user_with_key_hash,
                    OVERWRITE_USER_PATH,
                    lookup,
                )?,
                turn_off_message_logging: flag(
                    litellm.turn_off_message_logging,
                    TURN_OFF_LOGGING_PATH,
                    lookup,
                )?,
            },
            litellm_key_header_name: text(
                general.litellm_key_header_name,
                KEY_HEADER_PATH,
                lookup,
            )?,
            global_max_parallel_requests: parallel_requests(
                general.global_max_parallel_requests,
                lookup,
            )?,
            use_x_forwarded_for: flag(general.use_x_forwarded_for, FORWARDED_FOR_PATH, lookup)?,
        })
    }
}

// a bool flag accepts a YAML bool or one os.environ reference, and an empty variable counts as unset
fn flag<L>(value: Option<RawFlag>, path: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(false),
        Some(RawFlag::Boolean(enabled)) => Ok(enabled),
        Some(RawFlag::Text(reference)) => {
            let Some(variable) = reference.strip_prefix("os.environ/").map(str::to_owned) else {
                return Err(ConfigError::Environment {
                    source: betterlite_env::EnvError::Bool {
                        name: path.to_owned(),
                    },
                });
            };
            let resolved = resolve_string(reference, path, lookup)?;
            Ok(betterlite_env::flag(&variable, &resolved)?.unwrap_or(false))
        }
        Some(RawFlag::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn text<L>(value: Option<RawText>, path: &str, lookup: &L) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(None),
        Some(RawText::Text(text)) => resolve_string(text, path, lookup).map(Some),
        Some(RawText::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn parallel_requests<L>(value: Option<RawNumber>, lookup: &L) -> Result<Option<i64>, ConfigError>
where
    L: EnvironmentLookup,
{
    resolve_number(value, MAX_PARALLEL_PATH, lookup, parse_whole)
}

fn parse_whole(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.trim()
        .parse::<i64>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}

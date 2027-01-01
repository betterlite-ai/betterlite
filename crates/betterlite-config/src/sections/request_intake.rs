use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{resolve_number, resolve_string};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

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
    #[serde(rename = "forward_llm_provider_auth_headers")]
    forward_provider_auth: Option<RawFlag>,
    litellm_key_header_name: Option<RawText>,
    global_max_parallel_requests: Option<RawNumber>,
    use_x_forwarded_for: Option<RawFlag>,
}

#[derive(Debug, Default, Deserialize)]
struct RawLitellm {
    #[serde(rename = "forward_llm_provider_auth_headers")]
    forward_provider_auth: Option<RawFlag>,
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
        let [general_forward, module_forward] = flags(
            [general.forward_provider_auth, litellm.forward_provider_auth],
            [FORWARD_PATH, MODULE_FORWARD_PATH],
            lookup,
        )?;
        let [overwrite_user_with_key_hash, turn_off_message_logging] = flags(
            [
                litellm.overwrite_user_with_key_hash,
                litellm.turn_off_message_logging,
            ],
            [OVERWRITE_USER_PATH, TURN_OFF_LOGGING_PATH],
            lookup,
        )?;
        let forwarding = ForwardingSettings {
            general: general_forward,
            module: module_forward,
        };
        let logging = LoggingSettings {
            overwrite_user_with_key_hash,
            turn_off_message_logging,
        };
        let key_header = key_header(general.litellm_key_header_name, lookup)?;
        let parallel = resolve_number(
            general.global_max_parallel_requests,
            MAX_PARALLEL_PATH,
            lookup,
            parse_whole,
        )?;
        let forwarded_for = flag(general.use_x_forwarded_for, FORWARDED_FOR_PATH, lookup)?;
        Ok(Settings {
            forwarding,
            logging,
            litellm_key_header_name: key_header,
            global_max_parallel_requests: parallel,
            use_x_forwarded_for: forwarded_for,
        })
    }
}

// a stored litellm_settings row holds the bool or os.environ text the config file does, so it goes through the same flag convert, and a null reads as unset
pub fn parse_turn_off_message_logging<L>(value: &JsonValue, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let raw =
        Option::<RawFlag>::deserialize(value).map_err(|_error| ConfigError::InvalidScalar {
            path: TURN_OFF_LOGGING_PATH.to_owned(),
            value: false,
        })?;
    flag(raw, TURN_OFF_LOGGING_PATH, lookup)
}

fn flags<L>(
    values: [Option<RawFlag>; 2],
    paths: [&str; 2],
    lookup: &L,
) -> Result<[bool; 2], ConfigError>
where
    L: EnvironmentLookup,
{
    let [first, second] = values;
    let [first_path, second_path] = paths;
    Ok([
        flag(first, first_path, lookup)?,
        flag(second, second_path, lookup)?,
    ])
}

fn key_header<L>(value: Option<RawText>, lookup: &L) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(raw) = value else {
        return Ok(None);
    };
    let RawText::Text(reference) = raw else {
        return Err(ConfigError::InvalidScalar {
            path: KEY_HEADER_PATH.to_owned(),
            value: false,
        });
    };
    resolve_string(reference, KEY_HEADER_PATH, lookup).map(Some)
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

fn parse_whole(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.trim()
        .parse::<i64>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}

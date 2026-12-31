use serde::Deserialize;

use betterlite_models::passthrough_policies::generic_timeout::DEFAULT_TIMEOUT_SECONDS;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number, resolve_string};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

const AGENT_RUNTIME_PATH: &str = "general_settings.disable_bedrock_agent_runtime_passthrough";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    pass_through_request_timeout: Option<RawNumber>,
    #[serde(default, rename = "disable_bedrock_agent_runtime_passthrough")]
    agent_runtime_off: JsonValue,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub request_timeout: f64,
    pub bedrock_agent_runtime_disabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_TIMEOUT_SECONDS,
            bedrock_agent_runtime_disabled: false,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let request_timeout = resolve_number(
            self.general_settings.pass_through_request_timeout,
            "general_settings.pass_through_request_timeout",
            lookup,
            parse_float,
        )?;
        Ok(Settings {
            request_timeout: request_timeout.unwrap_or_else(|| Settings::default().request_timeout),
            bedrock_agent_runtime_disabled: agent_runtime_disabled(
                self.general_settings.agent_runtime_off,
                lookup,
            )?,
        })
    }
}

// LiteLLM reads a bool or a string and leaves the route open for anything else; text goes through the shared env flag parser
fn agent_runtime_disabled<L>(value: JsonValue, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let text = match value {
        JsonValue::Null => return Ok(false),
        JsonValue::Bool(flag) => return Ok(flag),
        JsonValue::String(text) => text,
        JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_) => {
            return Err(ConfigError::InvalidScalar {
                path: AGENT_RUNTIME_PATH.to_owned(),
                value: false,
            });
        }
    };
    let name = text
        .strip_prefix("os.environ/")
        .unwrap_or(AGENT_RUNTIME_PATH)
        .to_owned();
    let resolved = resolve_string(text, AGENT_RUNTIME_PATH, lookup)?;
    Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
}

use serde::Deserialize;

use betterlite_models::passthrough_policies::generic_timeout::DEFAULT_TIMEOUT_SECONDS;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number, resolve_string};
use crate::sections::Section;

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
    agent_runtime_off: Option<AgentRuntimeFlag>,
}

// the two shapes LiteLLM's check reads; a null reads as absent
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum AgentRuntimeFlag {
    Flag(bool),
    Text(String),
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

fn agent_runtime_disabled<L>(
    value: Option<AgentRuntimeFlag>,
    lookup: &L,
) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let text = match value {
        None => return Ok(false),
        Some(AgentRuntimeFlag::Flag(flag)) => return Ok(flag),
        Some(AgentRuntimeFlag::Text(raw)) => raw,
    };
    let Some(name) = text.strip_prefix("os.environ/").map(str::to_owned) else {
        // LiteLLM's string branch is str_to_bool, which counts only a trimmed "true" in any case, as B3620 compares it
        return Ok(text.trim().to_lowercase() == "true");
    };
    let resolved = resolve_string(text, AGENT_RUNTIME_PATH, lookup)?;
    Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
}

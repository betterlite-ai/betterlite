use betterlite_models::code_interpreter_config::InterceptionConfig;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const PARAMS_PATH: &str = "litellm_settings.code_interpreter_interception_params";
const CALLBACK_PATH: &str = "callback_settings.code_interpreter_interception";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLiteLlmSettings,
    #[serde(default)]
    callback_settings: RawCallbackSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlmSettings {
    #[serde(default, rename = "code_interpreter_interception_params")]
    params: Option<RawParams>,
}

#[derive(Debug, Default, Deserialize)]
struct RawCallbackSettings {
    #[serde(default)]
    code_interpreter_interception: Option<RawParams>,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    enabled_providers: Option<Vec<String>>,
    #[serde(default)]
    sandbox_tool_name: Option<String>,
}

pub type Settings = InterceptionConfig;

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // LiteLLM's initialize_from_proxy_config prefers the litellm_settings params and falls back to the callback's own entry
        if let Some(params) = self.litellm_settings.params {
            return convert_params(params, PARAMS_PATH, lookup);
        }
        self.callback_settings
            .code_interpreter_interception
            .map_or_else(
                || Ok(Settings::default()),
                |params| convert_params(params, CALLBACK_PATH, lookup),
            )
    }
}

fn convert_params<L>(params: RawParams, path: &str, lookup: &L) -> Result<Settings, ConfigError>
where
    L: EnvironmentLookup,
{
    let defaults = Settings::default();
    let sandbox_tool_name = params
        .sandbox_tool_name
        .map(|name| resolve_string(name, &format!("{path}.sandbox_tool_name"), lookup))
        .transpose()?;
    Ok(Settings {
        enabled: params.enabled.unwrap_or(defaults.enabled),
        enabled_providers: params.enabled_providers,
        sandbox_tool_name,
    })
}

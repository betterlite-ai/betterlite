use serde::Deserialize;

use self::resolve::context_config;
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::sections::Section;

mod resolve;
mod tests;

const PATH_ROOT: &str = "litellm_params.complexity_router_config";

// ComplexityRouterConfig's declaration defaults for the four keys this section reads
pub const DEFAULT_WINDOW_SIZE: usize = 3;
pub const DEFAULT_BUDGET_CHARS: usize = 8000;
pub const DEFAULT_PER_TURN_CHARS: Option<usize> = None;
pub const DEFAULT_INCLUDE_ASSISTANT_TURNS: bool = false;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    #[serde(default)]
    complexity_router_config: Option<RawRouterConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RawRouterConfig {
    #[serde(default, rename = "classifier_context_window_size")]
    window_size: Option<RawNumber>,
    #[serde(default, rename = "classifier_context_budget_chars")]
    budget_chars: Option<RawNumber>,
    #[serde(default, rename = "classifier_context_per_turn_chars")]
    per_turn_chars: Option<RawNumber>,
    #[serde(default, rename = "classifier_context_include_assistant_turns")]
    include_assistant: Option<RawFlag>,
}

// a bool arrives as a literal or an os.environ reference the proxy resolves before pydantic reads it
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Literal(bool),
    Text(String),
}

// the classifier input context of one deployment, with the declaration defaults filled in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub classifier_context_window_size: usize,
    pub classifier_context_budget_chars: usize,
    pub classifier_context_per_turn_chars: Option<usize>,
    pub classifier_context_include_assistant_turns: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            classifier_context_window_size: DEFAULT_WINDOW_SIZE,
            classifier_context_budget_chars: DEFAULT_BUDGET_CHARS,
            classifier_context_per_turn_chars: DEFAULT_PER_TURN_CHARS,
            classifier_context_include_assistant_turns: DEFAULT_INCLUDE_ASSISTANT_TURNS,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    // index-aligned with model_list; None when the deployment configures no router config at all
    pub deployments: Vec<Option<Config>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            deployments.push(
                deployment
                    .litellm_params
                    .complexity_router_config
                    .map(|raw| context_config(raw, index, lookup))
                    .transpose()?,
            );
        }
        Ok(Settings { deployments })
    }
}

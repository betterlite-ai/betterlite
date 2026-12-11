use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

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
    reasoning_effort: Option<RawEffort>,
}

// LiteLLM types reasoning_effort as a string, so any other type is refused where the value enters
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawEffort {
    Text(String),
    Other(IgnoredAny),
}

// the request params a deployment carries into every call, under the caller's own
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeploymentRequestParams {
    pub reasoning_effort: Option<String>,
}

// one entry per model_list item, in file order, so a deployment's params pair with its catalog row
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub deployments: Vec<DeploymentRequestParams>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let path = format!("model_list.{index}.litellm_params.reasoning_effort");
            let reasoning_effort = match deployment.litellm_params.reasoning_effort {
                None => None,
                Some(RawEffort::Text(text)) => Some(resolve_string(text, &path, lookup)?),
                Some(RawEffort::Other(_)) => {
                    return Err(ConfigError::InvalidScalar { path, value: false });
                }
            };
            deployments.push(DeploymentRequestParams { reasoning_effort });
        }
        Ok(Settings { deployments })
    }
}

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
    realtime_protocol: Option<RawProtocol>,
}

// LiteLLM declares the protocol as a string, so another type is refused where the value enters
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawProtocol {
    Text(String),
    Other(IgnoredAny),
}

// index-aligned with model_list, which the deployment catalog keeps in config order
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub deployments: Vec<Option<String>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let path = format!("model_list.{index}.litellm_params.realtime_protocol");
            let protocol = match deployment.litellm_params.realtime_protocol {
                None => None,
                Some(RawProtocol::Text(text)) => Some(resolve_string(text, &path, lookup)?),
                Some(RawProtocol::Other(_)) => {
                    return Err(ConfigError::InvalidScalar { path, value: false });
                }
            };
            deployments.push(protocol);
        }
        Ok(Settings { deployments })
    }
}

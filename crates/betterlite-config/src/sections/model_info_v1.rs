mod tests;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

const INFER_MODEL_FROM_KEYS_PATH: &str = "general_settings.infer_model_from_keys";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    infer_model_from_keys: Option<RawSetting>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    litellm_params: Option<RawParams>,
    model_info: Option<RawInfo>,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    litellm_credential_name: Option<String>,
}

// the model_info keys this route lays over the router's entries; no other section reads them
#[derive(Debug, Default, Deserialize)]
struct RawInfo {
    team_id: Option<String>,
    team_public_model_name: Option<String>,
    discoverable: Option<bool>,
    base_model: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSetting {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

// the per-deployment keys the route reads besides the typed parameters
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Deployment {
    pub litellm_credential_name: Option<String>,
    pub team_id: Option<String>,
    pub team_public_model_name: Option<String>,
    pub discoverable: Option<bool>,
    pub base_model: Option<String>,
}

// the flag model_info_v1 hands to the complete model list: only a real true adds the provider catalogue.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub infer_model_from_keys: bool,
    // index-aligned with model_list: the loader converts every entry in file order
    pub deployments: Vec<Deployment>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let infer = infer_model_from_keys(self.general_settings.infer_model_from_keys, lookup)?;
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            deployments.push(deployment.resolve(index, lookup)?);
        }
        Ok(Settings {
            infer_model_from_keys: infer,
            deployments,
        })
    }
}

impl RawDeployment {
    // set_model_list resolves every os.environ reference in litellm_params, this one included
    fn resolve<L>(self, index: usize, lookup: &L) -> Result<Deployment, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let declared = self
            .litellm_params
            .and_then(|params| params.litellm_credential_name);
        let litellm_credential_name = match declared {
            Some(name) => {
                let path = format!("model_list.{index}.litellm_params.litellm_credential_name");
                Some(resolve_string(name, &path, lookup)?)
            }
            None => None,
        };
        let info = self.model_info.unwrap_or_default();
        Ok(Deployment {
            litellm_credential_name,
            team_id: info.team_id,
            team_public_model_name: info.team_public_model_name,
            discoverable: info.discoverable,
            base_model: info.base_model,
        })
    }
}

// LiteLLM reads the setting with `if infer_model_from_keys:`, so only the YAML boolean true turns it on; an os.environ/ reference is read as the flag it names and any other scalar is rejected.
fn infer_model_from_keys<L>(value: Option<RawSetting>, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(setting) = value else {
        return Ok(false);
    };
    match setting {
        RawSetting::Boolean(enabled) => Ok(enabled),
        RawSetting::Text(text) => {
            let Some(name) = text.strip_prefix("os.environ/").map(str::to_owned) else {
                return Err(ConfigError::InvalidScalar {
                    path: INFER_MODEL_FROM_KEYS_PATH.to_owned(),
                    value: false,
                });
            };
            let resolved = resolve_string(text, INFER_MODEL_FROM_KEYS_PATH, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
        }
        RawSetting::Other(_) => Err(ConfigError::InvalidScalar {
            path: INFER_MODEL_FROM_KEYS_PATH.to_owned(),
            value: false,
        }),
    }
}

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
    infer_model_from_keys: Option<RawFlag>,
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
    discoverable: Option<RawFlag>,
    base_model: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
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
        let setting = self.general_settings.infer_model_from_keys;
        let infer = bool_of(setting, INFER_MODEL_FROM_KEYS_PATH, lookup)?.unwrap_or(false);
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
    // LiteLLM resolves every os.environ reference in the config before the Router is built, model_list included
    fn resolve<L>(self, index: usize, lookup: &L) -> Result<Deployment, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let declared = self
            .litellm_params
            .and_then(|params| params.litellm_credential_name);
        let path = format!("model_list.{index}.litellm_params.litellm_credential_name");
        let litellm_credential_name = resolve_text(declared, &path, lookup)?;
        let info = self.model_info.unwrap_or_default();
        let base = format!("model_list.{index}.model_info");
        let public = info.team_public_model_name;
        Ok(Deployment {
            litellm_credential_name,
            team_id: resolve_text(info.team_id, &format!("{base}.team_id"), lookup)?,
            team_public_model_name: resolve_text(
                public,
                &format!("{base}.team_public_model_name"),
                lookup,
            )?,
            discoverable: match info.discoverable {
                Some(setting) => bool_of(setting, &format!("{base}.discoverable"), lookup)?,
                None => None,
            },
            base_model: resolve_text(info.base_model, &format!("{base}.base_model"), lookup)?,
        })
    }
}

fn resolve_text(
    value: Option<String>,
    path: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<Option<String>, ConfigError> {
    let Some(text) = value else {
        return Ok(None);
    };
    Ok(Some(resolve_string(text, path, lookup)?))
}

// A YAML boolean is used as given, an os.environ/ reference is read as the flag it names, and an empty value counts as unset.
fn bool_of<L>(value: Option<RawFlag>, path: &str, lookup: &L) -> Result<Option<bool>, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(None),
        Some(RawFlag::Boolean(enabled)) => Ok(Some(enabled)),
        Some(RawFlag::Text(text)) => {
            let Some(name) = text.strip_prefix("os.environ/").map(str::to_owned) else {
                return Err(ConfigError::InvalidScalar {
                    path: path.to_owned(),
                    value: false,
                });
            };
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?)
        }
        Some(RawFlag::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

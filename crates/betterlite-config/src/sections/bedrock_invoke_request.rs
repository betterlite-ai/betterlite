mod tests;
pub mod values;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use serde::Deserialize;
use values::{CohereValues, RawCohere, RawValues, Values};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Raw {
    model_list: Vec<Deployment>,
    litellm_settings: RawCohere,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Deployment {
    litellm_params: RawValues,
}

#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub deployments: Vec<Values>,
    pub litellm_settings: CohereValues,
}

impl Settings {
    // The class defaults live globally; a deployment's litellm_params override them field by field.
    #[must_use]
    pub fn resolve(&self, index: usize) -> Values {
        let mut values = self.deployments.get(index).cloned().unwrap_or_default();
        values.cohere.fill_from(&self.litellm_settings);
        values
    }
}

impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, item) in self.model_list.into_iter().enumerate() {
            let prefix = format!("model_list.{index}.litellm_params");
            deployments.push(item.litellm_params.resolve(&prefix, lookup)?);
        }
        Ok(Settings {
            deployments,
            litellm_settings: self
                .litellm_settings
                .into_values("litellm_settings", lookup)?,
        })
    }
}

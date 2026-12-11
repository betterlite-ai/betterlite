mod tests;
pub mod values;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use serde::Deserialize;
use values::{RawValues, Values};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Raw {
    model_list: Vec<Deployment>,
    litellm_settings: RawValues,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Deployment {
    litellm_params: RawValues,
}

#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub deployments: Vec<Values>,
    pub litellm_settings: Values,
}

impl Settings {
    // The class defaults live globally; a deployment's litellm_params override them field by field.
    #[must_use]
    pub fn resolve(&self, index: usize) -> Values {
        let mut values = self.deployments.get(index).cloned().unwrap_or_default();
        let mut cohere = self.litellm_settings.cohere.clone();
        cohere.update(&values.cohere);
        values.cohere = cohere;
        values
    }
}

impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let deployments = self
            .model_list
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                item.litellm_params
                    .resolve(&format!("model_list.{index}.litellm_params"), lookup)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Settings {
            deployments,
            litellm_settings: self.litellm_settings.resolve("litellm_settings", lookup)?,
        })
    }
}

use std::collections::BTreeSet;

use serde::Deserialize;

use betterlite_models::decisions::Json;
use betterlite_models::token_rates::deployment::{DeploymentPricing, DeploymentPricingInput};

use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::raw::RawNumber;
use crate::resolve::{parse_money, resolve_number};
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct ModelList<V> {
    // the path form keeps a plain default out of the impl's bounds, so the Json view needs no Default on V
    #[serde(default = "Vec::new")]
    model_list: Vec<RawDeployment<V>>,
}

#[derive(Debug, Deserialize)]
struct RawDeployment<V> {
    // typed as the pricing input itself, so every other litellm_params key stays for the other views to claim
    litellm_params: Option<DeploymentPricingInput<V>>,
}

// A price's own text, so a long fraction reaches Decimal exactly; a list or a table fails this view at parse time.
pub type Raw = ModelList<String>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub deployments: Vec<DeploymentPricing>,
}

impl Section for ModelList<String> {
    type Settings = Settings;

    fn parse(source: &str) -> Result<(Self, BTreeSet<String>), ConfigError> {
        match parse_view::<Self>(source) {
            Ok(parsed) => Ok(parsed),
            Err(strict) => {
                // the text view stops at a list or a table, so the Json view finds which price key it was
                let Ok((loose, _ignored)) = parse_view::<ModelList<Json>>(source) else {
                    return Err(strict);
                };
                match first_container_path(&loose) {
                    Some(path) => Err(ConfigError::InvalidScalar { path, value: false }),
                    None => Err(strict),
                }
            }
        }
    }

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let Some(params) = deployment.litellm_params else {
                deployments.push(DeploymentPricing::default());
                continue;
            };
            let pricing = params.into_pricing(|wire, value| {
                let path = format!("model_list.{index}.litellm_params.{wire}");
                resolve_number(value.map(RawNumber::Text), &path, lookup, parse_money)
            })?;
            deployments.push(pricing);
        }
        Ok(Settings { deployments })
    }
}

fn first_container_path(loose: &ModelList<Json>) -> Option<String> {
    for (index, deployment) in loose.model_list.iter().enumerate() {
        let Some(params) = &deployment.litellm_params else {
            continue;
        };
        for (wire, value) in params.scalar_prices() {
            if matches!(value, Some(Json::List(_) | Json::Object(_))) {
                return Some(format!("model_list.{index}.litellm_params.{wire}"));
            }
        }
    }
    None
}

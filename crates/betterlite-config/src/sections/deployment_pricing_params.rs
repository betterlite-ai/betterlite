use serde::Deserialize;
use serde::de::IgnoredAny;

use betterlite_models::token_rates::deployment::{DeploymentPricing, DeploymentPricingInput};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_money, resolve_number};
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Deserialize)]
struct RawDeployment {
    // typed as the pricing input itself, so every other litellm_params key stays for the other views to claim
    litellm_params: Option<DeploymentPricingInput<RawPrice>>,
}

// RawNumber alone leaves a list out at parse time without a path, so the Other arm carries it to convert
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawPrice {
    Value(RawNumber),
    Other(IgnoredAny),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub deployments: Vec<DeploymentPricing>,
}

impl Section for Raw {
    type Settings = Settings;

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
                let number = match value {
                    None => None,
                    Some(RawPrice::Value(number)) => Some(number),
                    Some(RawPrice::Other(_)) => {
                        return Err(ConfigError::InvalidScalar { path, value: false });
                    }
                };
                resolve_number(number, &path, lookup, parse_money)
            })?;
            deployments.push(pricing);
        }
        Ok(Settings { deployments })
    }
}

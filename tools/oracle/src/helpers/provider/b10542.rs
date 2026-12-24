use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::catalog::BundledCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_provider::api::chat_params::ChatParams;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Call {
    model: String,
    custom_llm_provider: Option<String>,
    base_model: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

pub(crate) struct Op;

// get_supported_openai_params for the chat call type over the bundled catalog and cost map, one answer per call
impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let mut bundled = BundledCatalog::default();
        let catalog = bundled.get();
        let bytes = (bundled.asset)().or_config_error()?;
        let cost_map = ModelCostMap::parse(&bytes).or_config_error()?;
        let names = BTreeSet::new();
        let environment = BTreeMap::new();
        let resolution = ResolutionContext {
            catalog: &catalog,
            known_model_names: &names,
            custom_providers: &names,
            environment: &environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let parameters = ChatParams {
            resolution: &resolution,
            cost_map: &cost_map,
        };
        let answers: Vec<Option<Vec<String>>> = input
            .calls
            .iter()
            .map(|call| {
                parameters.supported(
                    &call.model,
                    call.custom_llm_provider.as_deref(),
                    call.base_model.as_deref(),
                )
            })
            .collect();
        serde_json::to_value(answers).or_value_error()
    }
}

#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource as _;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use rstest::rstest;
use serde_json::value::RawValue;

use super::{OpenAiParameters, provider_matches};

// The bundled tables B175 reads, without a router: the catalog and the cost map entries.
struct Fixture {
    catalog: Arc<ModelCatalog>,
    cost_map: ModelCostMap,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
}

impl Fixture {
    fn new() -> Self {
        let mut bundled = BundledCatalog::default();
        let catalog = bundled.get();
        let bytes = (BundledCatalog::default().asset)().expect("the bundled asset reads");
        let cost_map = ModelCostMap::parse(&bytes).expect("the bundled cost map parses");
        Self {
            catalog,
            cost_map,
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: BTreeMap::new(),
        }
    }
}

#[rstest]
#[case::gpt("gpt-4o-mini", "user", "reasoning_effort", "verbosity")]
#[case::o_series(
    "o3-mini",
    "reasoning_effort",
    "frequency_penalty",
    "parallel_tool_calls"
)]
#[case::gpt_5("gpt-5", "verbosity", "frequency_penalty", "top_p")]
#[case::unknown("not-a-real-openai-model", "reasoning_effort", "user", "verbosity")]
fn families_get_the_parameter_list_of_their_config(
    #[case] model: &str,
    #[case] listed: &str,
    #[case] absent: &str,
    #[case] gated: &str,
) {
    let fixture = Fixture::new();
    let resolution = ResolutionContext {
        catalog: &fixture.catalog,
        known_model_names: &fixture.known_model_names,
        custom_providers: &fixture.custom_providers,
        environment: &fixture.environment,
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let parameters = OpenAiParameters {
        resolution: &resolution,
        cost_map: &fixture.cost_map,
    };
    let names = parameters
        .supported_openai_params(model, Some("openai"))
        .expect("the parameter source is infallible")
        .expect("an openai model has a parameter list");
    assert!(names.contains(&listed.to_owned()));
    assert!(!names.contains(&absent.to_owned()));
    assert!(!names.contains(&gated.to_owned()));
}

#[test]
fn a_cost_entry_that_declares_function_calling_keeps_the_tool_parameters() {
    let fixture = Fixture::new();
    let resolution = ResolutionContext {
        catalog: &fixture.catalog,
        known_model_names: &fixture.known_model_names,
        custom_providers: &fixture.custom_providers,
        environment: &fixture.environment,
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let parameters = OpenAiParameters {
        resolution: &resolution,
        cost_map: &fixture.cost_map,
    };
    let names = parameters
        .supported_openai_params("o3-mini", Some("openai"))
        .expect("the parameter source is infallible")
        .expect("the o-series model has a parameter list");
    assert!(names.contains(&"tools".to_owned()));
    assert!(names.contains(&"tool_choice".to_owned()));
}

#[test]
fn the_entry_provider_must_match_the_requested_one() {
    let azure = RawValue::from_string(String::from(r#"{"litellm_provider": "azure"}"#))
        .expect("the fixture entry parses");
    let unconstrained = RawValue::from_string(String::from(r#"{"litellm_provider": null}"#))
        .expect("the fixture entry parses");
    assert!(!provider_matches(&azure, Some("openai")));
    assert!(provider_matches(&azure, Some("azure")));
    assert!(provider_matches(&unconstrained, Some("openai")));
}

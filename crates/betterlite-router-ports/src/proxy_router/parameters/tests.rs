#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource as _;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_catalog_keys::PotentialModelNames;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::params::capabilities::OpenAiCapability;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::value::RawValue;

use super::{OpenAiParameters, capability_entries, entry_capabilities, provider_matches};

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

// the ladder skips a candidate whose provider differs and takes the next one that resolves
#[test]
fn the_provider_check_keeps_the_matching_entry_over_a_mismatched_one() {
    let azure_entry = RawValue::from_string(String::from(
        r#"{"litellm_provider": "azure", "supports_function_calling": false}"#,
    ))
    .expect("the mismatched entry parses");
    let openai_entry = RawValue::from_string(String::from(
        r#"{"litellm_provider": "openai", "supports_function_calling": true}"#,
    ))
    .expect("the matching entry parses");
    let mut entries: IndexMap<String, Box<RawValue>> = IndexMap::new();
    entries.insert(String::from("openai/asked"), azure_entry);
    entries.insert(String::from("bare"), openai_entry);
    let names = PotentialModelNames {
        split_model: String::from("bare"),
        combined_model_name: String::from("openai/asked"),
        stripped_model_name: String::from("absent-stripped"),
        combined_stripped_model_name: String::from("openai/absent-stripped"),
        provider_prefixed_model_name: String::from("openai/absent"),
        custom_llm_provider: Some(String::from("openai")),
    };
    let (matched, bare) = capability_entries(
        &entries,
        "absent-model",
        &names,
        names.custom_llm_provider.as_deref(),
    );
    let capabilities = entry_capabilities(matched.as_ref(), bare.as_ref());
    assert!(capabilities.contains(&OpenAiCapability::FunctionCalling));
}

// the bare twin fills a capability the matched entry leaves unset
#[test]
fn the_bare_twin_fills_the_function_calling_the_matched_entry_lacks() {
    let openai_entry = RawValue::from_string(String::from(r#"{"litellm_provider": "openai"}"#))
        .expect("the matching entry parses");
    let bare_entry = RawValue::from_string(String::from(
        r#"{"litellm_provider": "azure", "supports_function_calling": true}"#,
    ))
    .expect("the bare entry parses");
    let mut entries: IndexMap<String, Box<RawValue>> = IndexMap::new();
    entries.insert(String::from("openai/asked"), openai_entry);
    entries.insert(String::from("bare"), bare_entry);
    let names = PotentialModelNames {
        split_model: String::from("bare"),
        combined_model_name: String::from("openai/asked"),
        stripped_model_name: String::from("absent-stripped"),
        combined_stripped_model_name: String::from("openai/absent-stripped"),
        provider_prefixed_model_name: String::from("openai/absent"),
        custom_llm_provider: Some(String::from("openai")),
    };
    let (matched, bare) = capability_entries(
        &entries,
        "absent-model",
        &names,
        names.custom_llm_provider.as_deref(),
    );
    let capabilities = entry_capabilities(matched.as_ref(), bare.as_ref());
    assert!(capabilities.contains(&OpenAiCapability::FunctionCalling));
}

#![cfg(test)]

mod dispatch_families;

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

use super::ChatParams;
use super::openai::{capability_entries, entry_capabilities, provider_matches};

// The bundled tables the lookup reads, without a router: the catalog and the cost map entries.
struct Fixture {
    catalog: Arc<ModelCatalog>,
    cost_map: ModelCostMap,
    names: BTreeSet<String>,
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
            names: BTreeSet::new(),
            environment: BTreeMap::new(),
        }
    }

    fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.names,
            custom_providers: &self.names,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }
}

fn supported(model: &str, provider: Option<&str>, base_model: Option<&str>) -> Option<Vec<String>> {
    let fixture = Fixture::new();
    let resolution = fixture.resolution();
    let parameters = ChatParams {
        resolution: &resolution,
        cost_map: &fixture.cost_map,
    };
    parameters.supported(model, provider, base_model)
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
    let resolution = fixture.resolution();
    let parameters = ChatParams {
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
    let names = supported("o3-mini", Some("openai"), None)
        .expect("the o-series model has a parameter list");
    assert!(names.contains(&"tools".to_owned()));
    assert!(names.contains(&"tool_choice".to_owned()));
}

#[rstest]
#[case::azure("gpt-4o", "azure", "stream_options")]
#[case::azure_o_series("o3-mini", "azure", "reasoning_effort")]
#[case::azure_gpt_5("gpt-5", "azure", "reasoning_effort")]
#[case::anthropic("claude-sonnet-4-5", "anthropic", "thinking")]
#[case::vertex_anthropic("claude-sonnet-4-5", "vertex_ai", "cache_control")]
#[case::bedrock_converse(
    "converse/anthropic.claude-3-5-sonnet-20240620-v1:0",
    "bedrock",
    "requestMetadata"
)]
#[case::bedrock_constant_converse(
    "anthropic.claude-3-5-sonnet-20240620-v1:0",
    "bedrock",
    "requestMetadata"
)]
#[case::bedrock_invoke(
    "invoke/anthropic.claude-3-5-sonnet-20240620-v1:0",
    "bedrock",
    "cache_control"
)]
#[case::bedrock_titan("amazon.titan-text-express-v1", "bedrock", "temperature")]
#[case::vertex_gemini("gemini-2.5-pro", "vertex_ai", "thinking")]
#[case::studio_gemini("gemini-2.5-flash", "gemini", "thinking")]
#[case::vertex_llama("meta/llama-3.1-405b-instruct-maas", "vertex_ai", "max_tokens")]
#[case::vertex_ai21("jamba-1.5-mini@001", "vertex_ai", "max_tokens")]
#[case::vertex_gpt_oss("openai/gpt-oss-120b-maas", "vertex_ai", "reasoning_effort")]
#[case::vertex_mistral("mistral-large@2407", "vertex_ai", "tools")]
fn each_filled_config_answers_its_list(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] listed: &str,
) {
    let names = supported(model, Some(provider), None).expect("a filled config has a list");
    assert!(names.contains(&listed.to_owned()), "{model}: {names:?}");
}

#[rstest]
#[case::unported_config("llama3.1-8b", Some("cerebras"))]
#[case::no_provider("not-a-model-anyone-maps", None)]
#[case::unknown_provider("gpt-4o", Some("not-a-provider"))]
fn a_config_without_a_port_or_a_provider_has_no_list(
    #[case] model: &str,
    #[case] provider: Option<&str>,
) {
    assert_eq!(supported(model, provider, None), None);
}

#[test]
fn a_provider_head_before_a_slash_names_the_config() {
    let names = supported("gpt-4o", Some("azure/eu"), None).expect("azure has a list");
    assert!(names.contains(&"stream_options".to_owned()));
}

// gpt-4 lacks response_format, so the gpt-4o hint adds it after every name of the model's own list
#[test]
fn a_base_model_hint_appends_the_names_the_model_lacks() {
    let own = supported("gpt-4", Some("openai"), None).expect("gpt-4 has a list");
    let joined = supported("gpt-4", Some("openai"), Some("gpt-4o")).expect("the joined list");
    assert!(!own.contains(&"response_format".to_owned()));
    assert_eq!(joined.get(..own.len()), Some(own.as_slice()));
    assert_eq!(joined.last().map(String::as_str), Some("response_format"));
}

// Azure's list repeats tools and tool_choice; only the joined list drops repeats, as dict.fromkeys does
#[test]
fn only_a_joined_list_drops_repeated_names() {
    let own = supported("gpt-4o", Some("azure"), None).expect("azure has a list");
    let joined = supported("my-deployment", Some("azure"), Some("gpt-4o")).expect("joined");
    let distinct: BTreeSet<&String> = own.iter().collect();
    assert_eq!(own.len(), 30);
    assert_eq!(joined.len(), distinct.len());
    assert_eq!(supported("gpt-4o", Some("azure"), Some("")), Some(own));
}

#[test]
fn an_azure_base_model_picks_the_config() {
    let names = supported("my-deployment", Some("azure"), Some("gpt-5")).expect("joined");
    assert!(names.contains(&"reasoning_effort".to_owned()));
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

// the ladder skips a candidate whose provider differs, and the bare twin fills what the matched entry leaves unset
#[rstest]
#[case::mismatched_entry_skipped(
    r#"{"litellm_provider": "azure", "supports_function_calling": false}"#,
    r#"{"litellm_provider": "openai", "supports_function_calling": true}"#
)]
#[case::bare_twin_fills(
    r#"{"litellm_provider": "openai"}"#,
    r#"{"litellm_provider": "azure", "supports_function_calling": true}"#
)]
fn the_capability_ladder_finds_function_calling(#[case] asked: &str, #[case] bare: &str) {
    let mut entries: IndexMap<String, Box<RawValue>> = IndexMap::new();
    for (name, entry) in [("openai/asked", asked), ("bare", bare)] {
        let raw = RawValue::from_string(entry.to_owned()).expect("the fixture entry parses");
        entries.insert(name.to_owned(), raw);
    }
    let names = PotentialModelNames {
        split_model: String::from("bare"),
        combined_model_name: String::from("openai/asked"),
        stripped_model_name: String::from("absent-stripped"),
        combined_stripped_model_name: String::from("openai/absent-stripped"),
        provider_prefixed_model_name: String::from("openai/absent"),
        custom_llm_provider: Some(String::from("openai")),
    };
    let (matched, twin) = capability_entries(
        &entries,
        "absent-model",
        &names,
        names.custom_llm_provider.as_deref(),
    );
    let capabilities = entry_capabilities(matched.as_ref(), twin.as_ref());
    assert!(capabilities.contains(&OpenAiCapability::FunctionCalling));
}

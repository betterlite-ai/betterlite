#![cfg(test)]

use crate::loader::{ConfigLoader, parse_view};
use crate::search_settings::{Raw, RawGeneral, Settings};
use crate::sections::settings::JsonValue;
use rstest::rstest;
use std::{collections::BTreeMap, fs, path::PathBuf};

fn load_settings(source: &str) -> Settings {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
    .sections
    .search_settings
}

#[rstest]
#[case::absent("{}", false)]
#[case::null("litellm_settings: {mcp_tool_search: null}", false)]
#[case::all(
    "litellm_settings: {mcp_semantic_tool_filter: {enabled: true}, websearch_interception_params: {enabled: false}, mcp_tool_search: {top_k: 100}}",
    true
)]
fn loads_search_settings(#[case] source: &str, #[case] present: bool) {
    let settings = load_settings(source);
    assert_eq!(settings.mcp_semantic_tool_filter.is_some(), present);
    assert_eq!(settings.websearch_interception_params.is_some(), present);
    assert_eq!(settings.mcp_tool_search.is_some(), present);
    if present {
        assert_eq!(settings.mcp_tool_search.as_ref().unwrap()["top_k"], 100_i64);
        assert_eq!(
            settings.mcp_semantic_tool_filter.as_ref().unwrap()["enabled"],
            true
        );
        assert_eq!(
            settings.websearch_interception_params.as_ref().unwrap()["enabled"],
            false
        );
    }
}

#[rstest]
#[case::absent("{}", None, None)]
#[case::top_level_null("search_tools: null", None, None)]
#[case::general_null("general_settings:\n  search_tools: null", None, None)]
#[case::top_level_only(
    "search_tools:\n  - search_tool_name: web\n    litellm_params:\n      search_provider: tavily\n      api_key: os.environ/TAVILY_KEY\n",
    Some(("web", "tavily", "os.environ/TAVILY_KEY")),
    None
)]
#[case::general_only(
    "general_settings:\n  search_tools:\n    - search_tool_name: team\n      litellm_params:\n        search_provider: perplexity\n        api_key: os.environ/PERPLEXITY_KEY\n",
    None,
    Some(("team", "perplexity", "os.environ/PERPLEXITY_KEY"))
)]
fn loads_configured_search_tools(
    #[case] source: &str,
    #[case] top: Option<(&str, &str, &str)>,
    #[case] general: Option<(&str, &str, &str)>,
) {
    let settings = load_settings(source);
    assert_search_tool(settings.search_tools, top);
    assert_search_tool(settings.general_search_tools, general);
}

fn assert_search_tool(value: Option<JsonValue>, expected: Option<(&str, &str, &str)>) {
    match expected {
        None => assert!(value.is_none()),
        Some((name, provider, api_key)) => {
            let tools = value.unwrap();
            assert_eq!(tools[0]["search_tool_name"], name);
            assert_eq!(tools[0]["litellm_params"]["search_provider"], provider);
            assert_eq!(tools[0]["litellm_params"]["api_key"], api_key);
        }
    }
}

#[test]
fn keeps_non_list_search_tools_values_intact() {
    let source =
        "search_tools:\n  search_tool_name: web\ngeneral_settings:\n  search_tools: disabled\n";
    let settings = load_settings(source);
    assert_eq!(
        settings.search_tools.as_ref().unwrap()["search_tool_name"],
        "web"
    );
    assert_eq!(settings.general_search_tools.as_ref().unwrap(), "disabled");
}

#[rstest]
#[case::top_level(
    "search_tools:\n  - search_tool_name: web\n    litellm_params:\n      api_key: literal-top-secret\n"
)]
#[case::general_settings(
    "general_settings:\n  search_tools:\n    - search_tool_name: team\n      litellm_params:\n        api_key: literal-general-secret\n"
)]
fn debug_redacts_literal_search_tool_api_keys(#[case] source: &str) {
    let (view, _ignored) = parse_view::<Raw>(source).expect("the raw view parses");
    let raw_output = format!("{view:?}");
    assert!(raw_output.contains("Raw"), "{raw_output}");
    assert!(!raw_output.contains("literal-"), "{raw_output}");
    let loaded_config = load_settings(source);
    let rendered = format!("{loaded_config:?}");
    assert!(rendered.contains("Settings"), "{rendered}");
    assert!(!rendered.contains("literal-"), "{rendered}");
}

#[test]
fn debug_redacts_general_raw_search_tools() {
    let general = RawGeneral {
        search_tools: Some(JsonValue::String("literal-general-secret".to_owned())),
    };
    let shown = format!("{general:?}");
    assert!(shown.contains("RawGeneral"), "{shown}");
    assert!(!shown.contains("literal-general-secret"), "{shown}");
}

// every search-settings seed loads through the same loader the gateway uses
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/search-settings-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).unwrap();
    let settings = load_settings(&source);
    assert!(
        settings.mcp_semantic_tool_filter.is_some()
            || settings.websearch_interception_params.is_some()
            || settings.mcp_tool_search.is_some()
    );
}

#![cfg(test)]

use crate::loader::ConfigLoader;
use rstest::rstest;
use std::{collections::BTreeMap, fs, path::PathBuf};

#[rstest]
#[case::absent("{}", false)]
#[case::null("litellm_settings: {mcp_tool_search: null}", false)]
#[case::all(
    "litellm_settings: {mcp_semantic_tool_filter: {enabled: true}, websearch_interception_params: {enabled: false}, mcp_tool_search: {top_k: 100}}",
    true
)]
fn loads_search_settings(#[case] source: &str, #[case] present: bool) {
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let settings = &loaded.sections.search_settings;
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
#[case::absent("{}", false)]
#[case::null("search_tools: null", false)]
#[case::present(
    "search_tools:\n  - search_tool_name: web\n    litellm_params:\n      search_provider: tavily\n      api_key: os.environ/TAVILY_KEY\n",
    true
)]
fn loads_top_level_search_tools(#[case] source: &str, #[case] present: bool) {
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let settings = &loaded.sections.search_settings;
    assert_eq!(settings.search_tools.is_some(), present);
    assert!(settings.general_search_tools.is_none());
    if present {
        let tools = settings.search_tools.as_ref().unwrap();
        assert_eq!(tools[0]["search_tool_name"], "web");
        assert_eq!(tools[0]["litellm_params"]["search_provider"], "tavily");
        assert_eq!(
            tools[0]["litellm_params"]["api_key"],
            "os.environ/TAVILY_KEY"
        );
    }
}

#[rstest]
#[case::absent("{}", false)]
#[case::null("general_settings:\n  search_tools: null", false)]
#[case::present(
    "general_settings:\n  search_tools:\n    - search_tool_name: team\n      litellm_params:\n        search_provider: perplexity\n",
    true
)]
fn loads_general_settings_search_tools(#[case] source: &str, #[case] present: bool) {
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let settings = &loaded.sections.search_settings;
    assert_eq!(settings.general_search_tools.is_some(), present);
    assert!(settings.search_tools.is_none());
    if present {
        let tools = settings.general_search_tools.as_ref().unwrap();
        assert_eq!(tools[0]["search_tool_name"], "team");
        assert_eq!(tools[0]["litellm_params"]["search_provider"], "perplexity");
    }
}

#[test]
fn keeps_non_list_search_tools_values_intact() {
    let source =
        "search_tools:\n  search_tool_name: web\ngeneral_settings:\n  search_tools: disabled\n";
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let settings = &loaded.sections.search_settings;
    assert_eq!(
        settings.search_tools.as_ref().unwrap()["search_tool_name"],
        "web"
    );
    assert_eq!(settings.general_search_tools.as_ref().unwrap(), "disabled");
}

// every search-settings seed loads through the same loader the gateway uses
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/search-settings-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).unwrap();
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let settings = &loaded.sections.search_settings;
    assert!(
        settings.mcp_semantic_tool_filter.is_some()
            || settings.websearch_interception_params.is_some()
            || settings.mcp_tool_search.is_some()
    );
}

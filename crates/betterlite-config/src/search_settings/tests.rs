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

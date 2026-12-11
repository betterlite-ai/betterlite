#![cfg(test)]

use crate::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;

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

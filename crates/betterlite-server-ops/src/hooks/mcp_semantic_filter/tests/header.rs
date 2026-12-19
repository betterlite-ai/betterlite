use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{data, json};
use crate::hooks::mcp_semantic_filter::SemanticToolFilterHook;
use crate::hooks::mcp_semantic_filter::header::truncate_csv_at_name;

#[test]
fn truncate_csv_keeps_a_csv_that_fits() {
    assert_eq!(truncate_csv_at_name("abc,def", 7_usize), "abc,def");
}

#[test]
fn truncate_csv_drops_the_name_that_crosses_the_limit() {
    assert_eq!(truncate_csv_at_name("ab,cd", 4_usize), "ab");
}

#[test]
fn truncate_csv_keeps_every_whole_name_before_the_cut() {
    assert_eq!(truncate_csv_at_name("aa,bb,cc", 6_usize), "aa,bb");
}

#[test]
fn truncate_csv_returns_empty_when_the_first_name_does_not_fit() {
    let csv = "a".repeat(151_usize);
    assert_eq!(truncate_csv_at_name(&csv, 150_usize), "");
}

#[test]
fn truncate_csv_returns_empty_when_no_comma_is_in_the_head() {
    assert_eq!(truncate_csv_at_name("abcdef", 3_usize), "");
}

#[test]
fn truncate_csv_keeps_a_name_that_ends_exactly_at_the_limit() {
    let name = "a".repeat(150_usize);
    let csv = format!("{name},tail");
    assert_eq!(truncate_csv_at_name(&csv, 150_usize), name);
}

#[test]
fn response_headers_returns_nothing_without_stats() {
    let request = data(&json!({"metadata": {}}));
    assert!(SemanticToolFilterHook::response_headers(&request).is_empty());
}

#[test]
fn response_headers_reports_stats_and_selected_names() {
    let request = data(&json!({
        "metadata": {
            "litellm_semantic_filter_stats": "3->2",
            "litellm_semantic_filter_tools": "weather_tool,search_tool"
        }
    }));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert_eq!(
        headers.get("x-litellm-semantic-filter").map(String::as_str),
        Some("3->2")
    );
    assert_eq!(
        headers
            .get("x-litellm-semantic-filter-tools")
            .map(String::as_str),
        Some("weather_tool,search_tool")
    );
}

#[test]
fn response_headers_read_litellm_metadata_when_present() {
    let request = data(&json!({
        "metadata": {"litellm_semantic_filter_stats": "1->0"},
        "litellm_metadata": {"litellm_semantic_filter_stats": "2->1"}
    }));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert_eq!(
        headers.get("x-litellm-semantic-filter").map(String::as_str),
        Some("2->1")
    );
}

#[test]
fn response_headers_return_nothing_for_empty_stats() {
    let request = data(&json!({"metadata": {"litellm_semantic_filter_stats": ""}}));
    assert!(SemanticToolFilterHook::response_headers(&request).is_empty());
}

#[test]
fn response_headers_ignore_a_stats_value_that_is_not_text() {
    let request = data(&json!({"metadata": {"litellm_semantic_filter_stats": 5}}));
    assert!(SemanticToolFilterHook::response_headers(&request).is_empty());
}

#[test]
fn response_headers_ignore_a_metadata_bucket_that_is_not_an_object() {
    let request = data(&json!({"metadata": "not an object"}));
    assert!(SemanticToolFilterHook::response_headers(&request).is_empty());
}

#[test]
fn response_headers_omit_the_names_header_when_the_csv_is_empty() {
    let request = data(&json!({
        "metadata": {
            "litellm_semantic_filter_stats": "1->0",
            "litellm_semantic_filter_tools": ""
        }
    }));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert_eq!(headers.len(), 1_usize);
    assert!(headers.contains_key("x-litellm-semantic-filter"));
}

fn metadata_request(stats: &str, tools: &str) -> JsonMap {
    let mut metadata = JsonMap::new();
    metadata.insert(
        "litellm_semantic_filter_stats".to_owned(),
        JsonValue::String(stats.to_owned()),
    );
    metadata.insert(
        "litellm_semantic_filter_tools".to_owned(),
        JsonValue::String(tools.to_owned()),
    );
    let mut request = JsonMap::new();
    request.insert("metadata".to_owned(), JsonValue::Object(metadata));
    request
}

#[test]
fn response_headers_cut_a_long_csv_at_a_whole_name() {
    let name = "a".repeat(150_usize);
    let request = metadata_request("2->2", &format!("{name},tail"));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert_eq!(
        headers
            .get("x-litellm-semantic-filter-tools")
            .map(String::as_str),
        Some(name.as_str())
    );
}

#[test]
fn response_headers_omit_the_names_header_when_the_first_name_is_too_long() {
    let request = metadata_request("1->1", &"b".repeat(151_usize));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert!(!headers.contains_key("x-litellm-semantic-filter-tools"));
}

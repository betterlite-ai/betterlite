#![cfg(test)]

mod reload;
mod routes;
mod support;
use super::decode::{SearchKind, decode_search_settings};
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use std::{fs, path::PathBuf};

#[rstest]
#[case::semantic(SearchKind::Semantic, r#"{"enabled":false,"embedding_model":"text-embedding-3-small","top_k":10,"similarity_threshold":0.3}"#)]
#[case::web(
    SearchKind::WebSearch,
    r#"{"enabled":false,"enabled_providers":[],"search_tool_name":null,"max_agentic_loops":null}"#
)]
#[case::tool(
    SearchKind::ToolSearch,
    r#"{"embedding_model":null,"top_k":5,"similarity_threshold":0.0,"core_tools":[]}"#
)]
fn distinct_defaults(#[case] kind: SearchKind, #[case] expected: &str) {
    let decoded = decode_search_settings(b"{}", kind).unwrap();
    let actual = serde_json::to_value(decoded).unwrap();
    let wanted: JsonValue = serde_json::from_str(expected).unwrap();
    assert_eq!(actual, wanted);
}

#[rstest]
#[case::semantic(
    SearchKind::Semantic,
    r#"{"top_k":"100.0","similarity_threshold":"1","enabled":"YES","unknown":true}"#
)]
#[case::tool(
    SearchKind::ToolSearch,
    r#"{"top_k":1.0,"similarity_threshold":false,"unknown":true}"#
)]
#[case::web(
    SearchKind::WebSearch,
    r#"{"max_agentic_loops":"1","enabled":1.0,"unknown":true}"#
)]
fn coerces_and_ignores_extras(#[case] kind: SearchKind, #[case] body: &str) {
    decode_search_settings(body.as_bytes(), kind).unwrap();
}

#[rstest]
#[case::top_zero(SearchKind::Semantic, r#"{"top_k":0}"#)]
#[case::top_high(SearchKind::ToolSearch, r#"{"top_k":101}"#)]
#[case::threshold_low(SearchKind::Semantic, r#"{"similarity_threshold":-0.01}"#)]
#[case::threshold_high(SearchKind::ToolSearch, r#"{"similarity_threshold":1.01}"#)]
#[case::fraction(SearchKind::Semantic, r#"{"top_k":1.5}"#)]
#[case::loops(SearchKind::WebSearch, r#"{"max_agentic_loops":0}"#)]
#[case::boolean(SearchKind::WebSearch, r#"{"enabled":"maybe"}"#)]
#[case::list(SearchKind::ToolSearch, r#"{"core_tools":[3]}"#)]
#[case::string(SearchKind::Semantic, r#"{"embedding_model":3}"#)]
#[case::syntax(SearchKind::Semantic, "{")]
#[case::shape(SearchKind::Semantic, "[]")]
fn rejects_invalid_settings(#[case] kind: SearchKind, #[case] body: &str) {
    decode_search_settings(body.as_bytes(), kind).unwrap_err();
}

#[rstest]
#[case::semantic(SearchKind::Semantic)]
#[case::web(SearchKind::WebSearch)]
#[case::tool(SearchKind::ToolSearch)]
fn replays_the_search_settings_corpus(
    #[case] kind: SearchKind,
    #[files("fuzz/corpus/search_settings/*")] path: PathBuf,
) {
    let bytes = fs::read(path).unwrap();
    let _result = decode_search_settings(&bytes, kind);
}

#[rstest]
#[case::minimum(
    SearchKind::Semantic,
    r#"{"top_k":1,"similarity_threshold":0}"#,
    "top_k",
    "1"
)]
#[case::maximum(
    SearchKind::ToolSearch,
    r#"{"top_k":100,"similarity_threshold":1}"#,
    "similarity_threshold",
    "1.0"
)]
#[case::underscores(SearchKind::Semantic, r#"{"top_k":"1_0"}"#, "top_k", "10")]
#[case::fraction_string(
    SearchKind::WebSearch,
    r#"{"max_agentic_loops":"1.0"}"#,
    "max_agentic_loops",
    "1"
)]
#[case::integer_decimal_string(SearchKind::Semantic, r#"{"top_k":"100.0"}"#, "top_k", "100")]
#[case::boolean_number(SearchKind::Semantic, r#"{"enabled":1.0}"#, "enabled", "true")]
#[case::boolean_false(SearchKind::WebSearch, r#"{"enabled":"off"}"#, "enabled", "false")]
#[case::bool_integer(SearchKind::ToolSearch, r#"{"top_k":true}"#, "top_k", "1")]
#[case::bool_float(
    SearchKind::Semantic,
    r#"{"similarity_threshold":false}"#,
    "similarity_threshold",
    "0.0"
)]
#[case::array(
    SearchKind::ToolSearch,
    r#"{"core_tools":["one","two"]}"#,
    "core_tools",
    r#"["one","two"]"#
)]
#[case::empty_string(
    SearchKind::Semantic,
    r#"{"embedding_model":""}"#,
    "embedding_model",
    "\"\""
)]
#[case::precise_loops(
    SearchKind::WebSearch,
    r#"{"max_agentic_loops":9007199254740993}"#,
    "max_agentic_loops",
    "9007199254740993"
)]
#[case::precise_string(
    SearchKind::WebSearch,
    r#"{"max_agentic_loops":"9007199254740993"}"#,
    "max_agentic_loops",
    "9007199254740993"
)]
#[case::null_optional(
    SearchKind::WebSearch,
    r#"{"max_agentic_loops":null}"#,
    "max_agentic_loops",
    "null"
)]
#[case::fraction_threshold(
    SearchKind::Semantic,
    r#"{"similarity_threshold":0.3}"#,
    "similarity_threshold",
    "0.3"
)]
fn accepted_values_are_preserved(
    #[case] kind: SearchKind,
    #[case] body: &str,
    #[case] field: &str,
    #[case] expected: &str,
) {
    let decoded = decode_search_settings(body.as_bytes(), kind).unwrap();
    let actual = serde_json::to_value(decoded).unwrap();
    assert_eq!(
        actual[field],
        serde_json::from_str::<JsonValue>(expected).unwrap()
    );
}

#[rstest]
#[case::bool_type(SearchKind::WebSearch, r#"{"enabled":0.5}"#, "bool_type")]
#[case::bool_parsing(SearchKind::WebSearch, r#"{"enabled":2}"#, "bool_parsing")]
#[case::bool_null(SearchKind::WebSearch, r#"{"enabled":null}"#, "bool_type")]
#[case::int_fraction(SearchKind::Semantic, r#"{"top_k":1.5}"#, "int_from_float")]
#[case::int_text(SearchKind::Semantic, r#"{"top_k":"1.5"}"#, "int_parsing")]
#[case::int_suffix(SearchKind::Semantic, r#"{"top_k":"1."}"#, "int_parsing")]
#[case::int_prefix(SearchKind::Semantic, r#"{"top_k":".0"}"#, "int_parsing")]
#[case::int_decimal_separator(SearchKind::Semantic, r#"{"top_k":"1.0_0"}"#, "int_parsing")]
#[case::int_exponent(SearchKind::Semantic, r#"{"top_k":"1e1"}"#, "int_parsing")]
#[case::int_type(SearchKind::Semantic, r#"{"top_k":[]}"#, "int_type")]
#[case::float_type(SearchKind::Semantic, r#"{"similarity_threshold":{}}"#, "float_type")]
#[case::float_text(
    SearchKind::Semantic,
    r#"{"similarity_threshold":"bad"}"#,
    "float_parsing"
)]
#[case::double_separator(SearchKind::Semantic, r#"{"top_k":"1__0"}"#, "int_parsing")]
#[case::start_separator(SearchKind::Semantic, r#"{"top_k":"_10"}"#, "int_parsing")]
#[case::end_separator(SearchKind::Semantic, r#"{"top_k":"10_"}"#, "int_parsing")]
#[case::nan(
    SearchKind::Semantic,
    r#"{"similarity_threshold":"NaN"}"#,
    "less_than_equal"
)]
#[case::low_score(
    SearchKind::Semantic,
    r#"{"similarity_threshold":-0.01}"#,
    "greater_than_equal"
)]
#[case::low_rank(SearchKind::Semantic, r#"{"top_k":0}"#, "greater_than_equal")]
#[case::high_score(
    SearchKind::Semantic,
    r#"{"similarity_threshold":1.01}"#,
    "less_than_equal"
)]
#[case::high_rank(SearchKind::Semantic, r#"{"top_k":101}"#, "less_than_equal")]
#[case::large_loops(
    SearchKind::WebSearch,
    r#"{"max_agentic_loops":1e30}"#,
    "int_parsing_size"
)]
#[case::list_type(SearchKind::ToolSearch, r#"{"core_tools":false}"#, "list_type")]
#[case::list_item(SearchKind::ToolSearch, r#"{"core_tools":[3]}"#, "string_type")]
#[case::scalar_string(SearchKind::Semantic, r#"{"embedding_model":3}"#, "string_type")]
#[tokio::test]
async fn validation_error_types(
    #[case] kind: SearchKind,
    #[case] body: &str,
    #[case] expected: &str,
) {
    use axum::{body::to_bytes, response::IntoResponse as _};
    let response = decode_search_settings(body.as_bytes(), kind)
        .unwrap_err()
        .into_response();
    assert_eq!(response.status().as_u16(), 422);
    let bytes = to_bytes(response.into_body(), 100_000).await.unwrap();
    let error: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error["detail"][0]["type"], expected);
}

#[test]
fn byte_limit_and_default_metadata() {
    use super::record::schema;
    use crate::settings_services::records::SettingsRecord as _;
    let record = decode_search_settings(b"{}", SearchKind::Semantic)
        .unwrap()
        .record(SearchKind::Semantic)
        .unwrap();
    assert_eq!(
        record.field_default("enabled"),
        Some(JsonValue::Bool(false))
    );
    assert_eq!(record.field_default("absent"), None);
    assert_eq!(
        record.schema().description,
        "Configuration for MCP Semantic Tool Filter"
    );
    assert_eq!(
        schema(SearchKind::WebSearch).unwrap().description,
        "Configuration for server-side web search interception"
    );
    let bytes = vec![b' '; 0x0010_0000];
    let at_limit = decode_search_settings(&bytes, SearchKind::Semantic).unwrap_err();
    assert!(matches!(at_limit, super::error::SearchError::Body(_)));
    let oversized = vec![b' '; 0x0010_0001];
    assert!(matches!(
        decode_search_settings(&oversized, SearchKind::Semantic),
        Err(super::error::SearchError::TooLarge)
    ));
}

#[rstest]
#[case::null("null", "model_attributes_type")]
#[case::empty("", "missing")]
#[case::list("[]", "model_attributes_type")]
#[case::text(r#""text""#, "model_attributes_type")]
#[case::invalid("{", "json_invalid")]
#[tokio::test]
async fn body_errors(#[case] body: &str, #[case] kind: &str) {
    use axum::{body::to_bytes, response::IntoResponse as _};
    let response = decode_search_settings(body.as_bytes(), SearchKind::Semantic)
        .unwrap_err()
        .into_response();
    assert_eq!(response.status().as_u16(), 422);
    let bytes = to_bytes(response.into_body(), 100_000).await.unwrap();
    let error: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error["detail"][0]["type"], kind);
    assert_eq!(error["detail"][0]["loc"][0], "body");
}

#[test]
fn native_model_ignores_extra_fields() {
    use betterlite_server_mcp::mcp::tool_search::settings::MCPToolSearchSettings;
    let settings: MCPToolSearchSettings =
        serde_json::from_str(r#"{"extra":true,"top_k":9}"#).unwrap();
    assert_eq!(settings.top_k, 9);
    assert_eq!(settings.embedding_model, None);
}

#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::{MCPToolSearchSettings, MCPToolSearchSettingsError};

fn stored(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

#[rstest]
#[case::null("null")]
#[case::empty("{}")]
fn from_json_without_fields_takes_the_defaults(#[case] text: &str) {
    assert_eq!(
        MCPToolSearchSettings::from_json(stored(text)).unwrap(),
        MCPToolSearchSettings::default()
    );
}

#[test]
fn from_json_reads_every_field() {
    let settings = MCPToolSearchSettings::from_json(stored(
        r#"{"embedding_model":"embed","top_k":100,"similarity_threshold":1.0,"core_tools":["search"]}"#,
    ))
    .unwrap();
    let expected = MCPToolSearchSettings {
        embedding_model: Some(String::from("embed")),
        top_k: 100,
        similarity_threshold: 1.0_f64,
        core_tools: vec![String::from("search")],
    };
    assert_eq!(settings, expected);
}

#[rstest]
#[case::zero(r#"{"top_k":0}"#)]
#[case::above(r#"{"top_k":101}"#)]
fn from_json_rejects_top_k_outside_one_to_a_hundred(#[case] text: &str) {
    assert!(matches!(
        MCPToolSearchSettings::from_json(stored(text)),
        Err(MCPToolSearchSettingsError::TopKOutOfRange)
    ));
}

#[rstest]
#[case::below(r#"{"similarity_threshold":-0.1}"#)]
#[case::above(r#"{"similarity_threshold":1.1}"#)]
fn from_json_rejects_a_threshold_outside_zero_to_one(#[case] text: &str) {
    assert!(matches!(
        MCPToolSearchSettings::from_json(stored(text)),
        Err(MCPToolSearchSettingsError::SimilarityThresholdOutOfRange)
    ));
}

#[rstest]
#[case::core_tools_text(r#"{"top_k":3,"core_tools":"search"}"#)]
#[case::top_k_text(r#"{"top_k":"many"}"#)]
#[case::not_an_object(r#""settings""#)]
fn from_json_keeps_the_cause_of_a_wrong_type(#[case] text: &str) {
    let error = MCPToolSearchSettings::from_json(stored(text)).unwrap_err();
    assert!(
        matches!(&error, MCPToolSearchSettingsError::Invalid(cause) if cause.is_data()),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .starts_with("mcp_tool_search has a field of the wrong type: "),
        "{error}"
    );
}

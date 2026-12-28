#![cfg(test)]
use super::apply_stream_options;
use betterlite_models::controls::json_value::JsonValue;
use indexmap::IndexMap;
use rstest::rstest;

fn usage_options(include_usage: Option<bool>) -> JsonValue {
    let mut options = IndexMap::new();
    if let Some(flag) = include_usage {
        options.insert(String::from("include_usage"), JsonValue::Bool(flag));
    }
    JsonValue::Object(options)
}

#[rstest]
#[case::openai("https://api.openai.com/v1")]
#[case::regional("https://eu.api.openai.com/v1")]
fn openai_backed_base_gets_include_usage(#[case] api_base: &str) {
    let mut optional = IndexMap::new();
    apply_stream_options(&mut optional, api_base);
    assert_eq!(
        optional.get("stream_options"),
        Some(&usage_options(Some(true)))
    );
    assert_eq!(optional.len(), 1);
}

#[test]
fn custom_base_gets_no_stream_options() {
    let mut optional = IndexMap::new();
    apply_stream_options(&mut optional, "http://127.0.0.1:9/v1");
    assert!(optional.is_empty());
}

#[test]
fn an_unparsable_base_gets_no_stream_options() {
    let mut optional = IndexMap::new();
    apply_stream_options(&mut optional, "http://[::1/v1");
    assert!(optional.is_empty());
}

#[rstest]
#[case::declined_openai(Some(false), "https://api.openai.com/v1")]
#[case::declined_custom(Some(false), "http://127.0.0.1:9/v1")]
#[case::empty_openai(None, "https://api.openai.com/v1")]
#[case::empty_custom(None, "http://127.0.0.1:9/v1")]
fn caller_stream_options_go_out_as_given(
    #[case] include_usage: Option<bool>,
    #[case] api_base: &str,
) {
    let mut optional = IndexMap::new();
    optional.insert(String::from("stream_options"), usage_options(include_usage));
    apply_stream_options(&mut optional, api_base);
    assert_eq!(
        optional.get("stream_options"),
        Some(&usage_options(include_usage))
    );
    assert_eq!(optional.len(), 1);
}

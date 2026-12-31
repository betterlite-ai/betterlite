#![cfg(test)]

use indexmap::IndexMap;
use rstest::rstest;

use crate::sections::deployment_request_params::text_params::TextDefaults;
use crate::sections::settings::JsonValue;

const CONFIGURED: &str = r#"{"best_of":2,"echo":true,"allowed_openai_params":["temperature"]}"#;

fn kwargs(json: &str) -> IndexMap<String, JsonValue> {
    serde_json::from_str(json).unwrap()
}

// a caller value stays, false and [] included, while an absent or null one takes the deployment's
#[rstest]
#[case::absent("{}", CONFIGURED)]
#[case::null(
    r#"{"best_of":null,"echo":null,"allowed_openai_params":null}"#,
    CONFIGURED
)]
#[case::caller(
    r#"{"best_of":3,"echo":false,"allowed_openai_params":[]}"#,
    r#"{"best_of":3,"echo":false,"allowed_openai_params":[]}"#
)]
#[case::zero(
    r#"{"best_of":0}"#,
    r#"{"best_of":0,"echo":true,"allowed_openai_params":["temperature"]}"#
)]
#[case::mixed(
    r#"{"echo":false,"prompt":"hi"}"#,
    r#"{"echo":false,"prompt":"hi","best_of":2,"allowed_openai_params":["temperature"]}"#
)]
fn fill_keeps_caller_values(#[case] caller: &str, #[case] expected: &str) {
    let defaults = TextDefaults {
        api_version: Some("2024-06-01".to_owned()),
        best_of: Some(2),
        echo: Some(true),
        allowed_openai_params: Some(vec!["temperature".to_owned()]),
    };
    let mut merged = kwargs(caller);
    defaults.fill(&mut merged, "openai");
    assert_eq!(merged, kwargs(expected));
}

#[test]
fn unset_defaults_leave_the_request_alone() {
    let mut merged = kwargs(r#"{"best_of":null}"#);
    TextDefaults::default().fill(&mut merged, "openai");
    assert_eq!(merged, kwargs(r#"{"best_of":null}"#));
}

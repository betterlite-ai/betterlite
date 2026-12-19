#![cfg(test)]

use super::key_alias_from;
use rstest::rstest;

#[rstest]
#[case::neither("{}", None)]
#[case::framework(r#"{"litellm_metadata":{"user_api_key_alias":"primary"},"metadata":{"user_api_key_alias":"fallback"}}"#,Some("primary"))]
#[case::regular(r#"{"metadata":{"user_api_key_alias":"regular"}}"#, Some("regular"))]
#[case::empty_primary(
    r#"{"litellm_metadata":{"user_api_key_alias":""},"metadata":{"user_api_key_alias":"second"}}"#,
    Some("second")
)]
#[case::null(
    r#"{"litellm_metadata":null,"metadata":{"user_api_key_alias":null}}"#,
    None
)]
#[case::empty(r#"{"metadata":{"user_api_key_alias":""}}"#, None)]
fn preference(#[case] source: &str, #[case] expected: Option<&str>) {
    let data = serde_json::from_str(source).unwrap();
    assert_eq!(key_alias_from(&data), expected);
}

#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::{Raw, Settings};
use crate::loader::{ConfigError, ConfigLoader, parse_view};

fn load(yaml: &str) -> Result<Settings, ConfigError> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)?;
    Ok(config.sections.anthropic_messages_routes)
}

const STRIP_FALSE: &str = "litellm_settings:\n  strip_anthropic_total_tokens: false\n";
const STRIP_NULL: &str = "litellm_settings:\n  strip_anthropic_total_tokens: null\n";
const STRIP_TRUE: &str = "litellm_settings:\n  strip_anthropic_total_tokens: true\n";
const STRIP_TEXT: &str = "litellm_settings:\n  strip_anthropic_total_tokens: \"true\"\n";
const STRIP_NUMBER: &str = "litellm_settings:\n  strip_anthropic_total_tokens: 1\n";
const STRIP_MAPPING: &str = "litellm_settings:\n  strip_anthropic_total_tokens:\n    on: true\n";

#[rstest]
#[case::omitted("{}", Ok(false))]
#[case::empty_litellm_settings("litellm_settings: {}\n", Ok(false))]
#[case::litellm_settings_null("litellm_settings: null\n", Ok(false))]
#[case::strip_false(STRIP_FALSE, Ok(false))]
#[case::strip_null(STRIP_NULL, Ok(false))]
#[case::strip_true(STRIP_TRUE, Ok(true))]
#[case::strip_text(STRIP_TEXT, Err("invalid_scalar"))]
#[case::strip_number(STRIP_NUMBER, Err("invalid_scalar"))]
#[case::strip_mapping(STRIP_MAPPING, Err("invalid_scalar"))]
fn loads_message_route_settings(
    #[case] yaml: &str,
    #[case] expected_value: Result<bool, &'static str>,
) {
    match (load(yaml), expected_value) {
        (Ok(settings), Ok(strip)) => {
            assert_eq!(settings.strip_anthropic_total_tokens, strip);
        }
        (Err(ConfigError::InvalidScalar { path, .. }), Err("invalid_scalar")) => {
            assert_eq!(path, "litellm_settings.strip_anthropic_total_tokens");
        }
        (other, actual) => panic!("expected {actual:?}, got {other:?}"),
    }
}

#[test]
fn default_keeps_the_usage_total() {
    assert!(!Settings::default().strip_anthropic_total_tokens);
}

#[rstest]
#[case::without_strip("litellm_settings:\n  vendor_flag: true\n")]
#[case::with_strip(
    "litellm_settings:\n  strip_anthropic_total_tokens: true\n  vendor_flag: true\n"
)]
fn unknown_siblings_remain_unsupported(#[case] yaml: &str) {
    let (_, ignored) = parse_view::<Raw>(yaml).unwrap();
    assert!(ignored.contains("litellm_settings.vendor_flag"));
    let ConfigError::Unsupported { paths } = load(yaml).unwrap_err() else {
        panic!("the unknown sibling must be rejected");
    };
    assert!(
        paths
            .iter()
            .any(|path| path == "litellm_settings.vendor_flag")
    );
}

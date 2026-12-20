#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::Settings;
use crate::loader::{ConfigError, ConfigLoader};

fn loaded(source: &str) -> Result<Settings, ConfigError> {
    Ok(ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)?
    .sections
    .mcp_registry)
}

#[rstest]
#[case::absent("", false)]
#[case::null("general_settings:\n  enable_mcp_registry: null", false)]
#[case::enabled("general_settings:\n  enable_mcp_registry: true", true)]
#[case::disabled("general_settings:\n  enable_mcp_registry: false", false)]
fn a_boolean_or_absent_key_loads(#[case] source: &str, #[case] expected: bool) {
    assert_eq!(loaded(source).unwrap().enabled, expected);
}

#[rstest]
#[case::string("general_settings:\n  enable_mcp_registry: \"true\"")]
#[case::number("general_settings:\n  enable_mcp_registry: 1")]
#[case::list("general_settings:\n  enable_mcp_registry: [true]")]
#[case::mapping("general_settings:\n  enable_mcp_registry: {value: true}")]
fn a_non_boolean_value_is_a_load_error(#[case] source: &str) {
    let error = loaded(source).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("general_settings.enable_mcp_registry"),
        "{error}"
    );
}

#![cfg(test)]
use crate::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::absent("", false, false)]
#[case::null(
    "general_settings: {require_key_mcp_access_defined: null, require_end_user_mcp_access_defined: null}",
    false,
    false
)]
#[case::key(
    "general_settings: {require_key_mcp_access_defined: true}",
    true,
    false
)]
#[case::end_user(
    "general_settings: {require_end_user_mcp_access_defined: true}",
    false,
    true
)]
#[case::explicit_false(
    "general_settings: {require_key_mcp_access_defined: false, require_end_user_mcp_access_defined: false}",
    false,
    false
)]
fn loads_requirements(#[case] text: &str, #[case] key: bool, #[case] end: bool) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .unwrap();
    let settings = config.sections.mcp_access_requirements;
    assert_eq!(settings.require_key_mcp_access_defined, key);
    assert_eq!(settings.require_end_user_mcp_access_defined, end);
}

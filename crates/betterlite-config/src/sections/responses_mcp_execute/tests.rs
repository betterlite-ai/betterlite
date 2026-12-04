#![cfg(test)]

use crate::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::unset(None, 100)]
#[case::empty(Some(""), 100)]
#[case::override_value(Some("3"), 3)]
#[case::zero(Some("0"), 0)]
#[case::negative(Some("-2"), -2)]
#[case::invalid(Some("bad"), 100)]
#[case::padded(Some(" 3 "), 3)]
#[case::blank(Some(" \t\n"), 100)]
#[case::padded_negative(Some(" -2 "), -2)]
#[case::overflow(Some("9223372036854775808"), 100)]
fn loads_settings(#[case] value: Option<&str>, #[case] expected: i64) {
    let mut lookup = BTreeMap::new();
    if let Some(text) = value {
        lookup.insert("MAXIMUM_TRACEBACK_LINES_TO_LOG".to_owned(), text.to_owned());
    }
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    assert_eq!(
        config.sections.responses_mcp_execute.traceback_lines,
        expected
    );
}

#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::{LEGACY_RATE_LIMITING_VARIABLE, Raw};
use crate::sections::Section;

fn legacy_selected(value: Option<&str>) -> bool {
    let mut environment = BTreeMap::new();
    if let Some(text) = value {
        environment.insert(LEGACY_RATE_LIMITING_VARIABLE.to_owned(), text.to_owned());
    }
    Raw::default()
        .convert(&environment)
        .expect("the section converts")
        .legacy_multi_instance_rate_limiting
}

#[test]
fn default_keeps_the_v3_limiter() {
    assert!(!legacy_selected(None));
}

#[test]
fn lowercase_true_selects_the_legacy_limiter() {
    assert!(legacy_selected(Some("true")));
}

#[test]
fn capitalized_true_selects_the_legacy_limiter() {
    assert!(legacy_selected(Some("True")));
    assert!(legacy_selected(Some("TRUE")));
    assert!(legacy_selected(Some("tRuE")));
}

#[rstest]
#[case("false")]
#[case("1")]
#[case("yes")]
#[case("on")]
#[case("")]
#[case(" true")]
#[case("true ")]
fn other_text_keeps_the_v3_limiter(#[case] text: &str) {
    assert!(!legacy_selected(Some(text)));
}

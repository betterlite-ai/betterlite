#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::ConfigLoader;
use crate::sections::tinyfish_route::ALLOW_AUTHENTICATED_RUNS_VARIABLE;
use crate::sections::tinyfish_route::Settings;

fn load(environment: &[(&str, &str)]) -> Settings {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }
        .load("{}")
        .unwrap()
        .sections
        .tinyfish_route
}

#[test]
fn authenticated_runs_are_off_when_the_variable_is_unset() {
    assert_eq!(load(&[]), Settings::default());
}

#[rstest]
#[case::exact("true")]
#[case::uppercase("TRUE")]
#[case::mixed_case("True")]
#[case::surrounding_whitespace("  true \n")]
fn authenticated_runs_are_on_for_true(#[case] value: &str) {
    assert!(load(&[(ALLOW_AUTHENTICATED_RUNS_VARIABLE, value)]).allow_authenticated_runs);
}

#[rstest]
#[case::one("1")]
#[case::yes("yes")]
#[case::on("on")]
#[case::false_value("false")]
#[case::empty("")]
#[case::blank("   ")]
#[case::true_then_more("truex")]
#[case::other("enabled")]
fn authenticated_runs_stay_off_for_every_other_value(#[case] value: &str) {
    assert!(!load(&[(ALLOW_AUTHENTICATED_RUNS_VARIABLE, value)]).allow_authenticated_runs);
}

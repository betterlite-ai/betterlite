#![cfg(test)]

use std::fs;
use std::path::Path;

use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::helpers::{HelperRun, run_case};
use rstest::rstest;

#[rstest]
#[case::block_absent("block-absent")]
#[case::enabled_false("enabled-false")]
#[case::enabled_missing("enabled-missing")]
#[case::enabled_defaults("enabled-defaults")]
#[case::enabled_custom_values("enabled-custom-values")]
#[case::enabled_without_router("enabled-without-router")]
fn replays_b138_against_litellm(#[case] name: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let path = format!("cases/helpers/semantic-filter-startup/{name}.yaml");
    let source = fs::read_to_string(root.join(path)).unwrap();
    let case = serde_saphyr::from_str::<HelperCase>(&source).unwrap();
    let result = run_case(&[crate::GROUP], &case, false).unwrap();
    assert!(matches!(result, HelperRun::Match));
}

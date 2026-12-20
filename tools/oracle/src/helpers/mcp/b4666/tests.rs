#![cfg(test)]
use super::Op;
use betterlite_oracle_helper_api::helper::Helper as _;
use betterlite_oracle_runner::case::helper::{HelperCase, validate_helper};
use betterlite_oracle_runner::helpers::{HelperRun, run_case};
use rstest::rstest;
use std::{fs, path::PathBuf};
#[rstest]
fn helper_cases(
    #[base_dir = "../../.."]
    #[files("cases/helpers/mcp-upstream-grant-bridging/*.yaml")]
    path: PathBuf,
) {
    let source = fs::read_to_string(&path).unwrap();
    let case: HelperCase = serde_saphyr::from_str(&source).unwrap();
    validate_helper(&path, &case).unwrap();
    assert_eq!(case.call.operation, "b4666");
    assert!(matches!(
        run_case(&[crate::GROUP], &case, false).unwrap(),
        HelperRun::Match
    ));
}
#[test]
fn production_lifetime_adapter() {
    let answer = Op::decode_and_run(
        &serde_json::json!({"function":"classify_lifetime","values":[0_i64,0.4_f64,"1_0",null]}),
    )
    .unwrap();
    assert_eq!(
        answer,
        serde_json::json!(["expired", 1_i64, 10_i64, "unspecified"])
    );
}

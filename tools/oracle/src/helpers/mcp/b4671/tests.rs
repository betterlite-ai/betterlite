#![cfg(test)]
use super::Op;
use betterlite_oracle_helper_api::helper::Helper as _;
use betterlite_oracle_runner::case::helper::{HelperCase, validate_helper};
use betterlite_oracle_runner::helpers::{HelperRun, run_case};
use rstest::rstest;
use std::fs;
use std::path::PathBuf;

#[rstest]
fn every_access_case_agrees_with_litellm(
    #[base_dir = "../../.."]
    #[files("cases/helpers/mcp-access/*.yaml")]
    path: PathBuf,
) {
    let source = fs::read_to_string(&path).unwrap();
    let case: HelperCase = serde_saphyr::from_str(&source).unwrap();
    validate_helper(&path, &case).unwrap();
    assert_eq!(case.call.operation, "b4671");
    assert!(matches!(
        run_case(&[crate::GROUP], &case, false).unwrap(),
        HelperRun::Match
    ));
}

#[test]
fn helper_uses_production_source_copy_and_attribution() {
    let answer = Op::decode_and_run(
        &serde_json::json!({"function":"source_own","fresh":true,"explicit":true}),
    )
    .unwrap();
    assert_eq!(answer["fresh"], true);
    assert_eq!(answer["explicit"], true);
    assert_eq!(answer["admitted"], false);
    assert_eq!(answer["identity"]["api_key"], serde_json::json!(null));
    let selected = Op::decode_and_run(&serde_json::json!({"function":"attribution","server":"s","sources":[{"team_id":"z","org_id":"z-org","servers":["s"]},{"team_id":"a","org_id":"a-org","servers":["s"]}]})).unwrap();
    assert_eq!(
        selected,
        serde_json::json!({"team_id":"a","org_id":"a-org"})
    );
}

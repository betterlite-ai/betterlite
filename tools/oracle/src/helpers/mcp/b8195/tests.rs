#![cfg(test)]
use super::Op;
use betterlite_oracle_helper_api::helper::Helper as _;
use betterlite_oracle_runner::case::helper::{HelperCase, validate_helper};
use betterlite_oracle_runner::helpers::{HelperRun, run_case};
use rstest::rstest;
use serde_json::json;
use std::fs;
use std::path::PathBuf;

#[test]
fn decodes_filter_metadata() {
    let input = json!({"calls": [{
        "function": "filter",
        "server": {"server_id": "id", "name": "id", "transport": "http",
            "allowed_tools": [], "mcp_info": {"tool_allowlist_enforced": true}},
        "tools": ["read"]
    }]});
    Op::check(&input).unwrap();
    assert_eq!(
        Op::decode_and_run(&input).unwrap(),
        json!({"answers": [{"tools": []}]})
    );
}

#[rstest]
fn replays_scoping_cases(
    #[base_dir = "../../.."]
    #[files("cases/helpers/mcp-ops-scoping/*.yaml")]
    path: PathBuf,
) {
    let source = fs::read_to_string(&path).unwrap();
    let case: HelperCase = serde_saphyr::from_str(&source).unwrap();
    validate_helper(&path, &case).unwrap();
    assert_eq!(case.call.operation, "b8195");
    assert!(matches!(
        run_case(&[crate::GROUP], &case, false).unwrap(),
        HelperRun::Match
    ));
}

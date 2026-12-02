#![cfg(test)]

use std::fs;
use std::path::Path;

use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::helpers::{HelperRun, ORACLE_DIR, run_case};
use rstest::rstest;

#[rstest]
#[case("forged-controls.yaml")]
#[case("final-handoff-order.yaml")]
#[case("principal-budget-projection.yaml")]
#[case("provider-auth-forwarding.yaml")]
#[case("query-version-and-cache.yaml")]
#[case("snapshot-and-metadata-order.yaml")]
#[case("turn-off-logging-and-agentic-drop.yaml")]
fn request_intake_helper_cases_match(#[case] name: &str) {
    assert_request_intake_case(name);
}

fn assert_request_intake_case(name: &str) {
    let folder = Path::new(ORACLE_DIR).join("cases/api/request-intake");
    let source = fs::read_to_string(folder.join(name)).expect("helper case file");
    let case: HelperCase = serde_saphyr::from_str(&source).expect("helper case");
    assert!(
        matches!(
            run_case(&[crate::GROUP], &case, false).expect("helper runs"),
            HelperRun::Match
        ),
        "{name}"
    );
}

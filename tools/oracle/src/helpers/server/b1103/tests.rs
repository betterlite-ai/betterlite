#![cfg(test)]

use std::fs;
use std::path::Path;

use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::helpers::{HelperRun, ORACLE_DIR, run_case};
use rstest::rstest;

#[rstest]
#[case("alias-after-policy.yaml")]
#[case("credential-override-after-safe-view.yaml")]
#[case("team-project-metadata-order.yaml")]
fn request_setup_helper_cases_match(#[case] name: &str) {
    assert_request_setup_case(name);
}

fn assert_request_setup_case(name: &str) {
    let folder = Path::new(ORACLE_DIR).join("cases/api/request-setup");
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

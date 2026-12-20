#![cfg(test)]

use std::fs;
use std::path::Path;

use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::helpers::{HelperRun, ORACLE_DIR, run_case};
use rstest::rstest;

#[rstest]
#[case("partial-update-preserves-account.yaml")]
#[case("empty-api-key-needs-certificate-pair.yaml")]
#[case("delete-restores-first-boot-values.yaml")]
#[case("viewer-read-is-masked.yaml")]
#[case("whoami-receives-current-authentication.yaml")]
#[case("probe-denial-and-wrong-manager.yaml")]
#[case("non-admin-and-malformed-body.yaml")]
fn cyberark_config_helper_cases_match(#[case] name: &str) {
    let folder = Path::new(ORACLE_DIR).join("cases/management/cyberark-config");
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

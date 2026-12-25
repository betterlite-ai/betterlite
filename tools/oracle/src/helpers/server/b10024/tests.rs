#![cfg(test)]

use std::fs;
use std::path::Path;

use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::helpers::{HelperRun, ORACLE_DIR, run_case};
use rstest::rstest;

#[rstest]
#[case::unanimous_forbidden_keeps_status("scim-access-state/unanimous-forbidden-keeps-status")]
#[case::mixed_failures_report_server_error("scim-access-state/mixed-failures-report-server-error")]
#[case::write_status_from_error("scim-roster-writes/write-status-from-error")]
fn replays_b10024_roster_write_failures_against_litellm(#[case] name: &str) {
    let root = Path::new(ORACLE_DIR);
    let source = fs::read_to_string(root.join(format!("cases/helpers/{name}.yaml"))).unwrap();
    let case = serde_saphyr::from_str::<HelperCase>(&source).unwrap();
    let result = run_case(&[crate::GROUP], &case, false).unwrap();
    assert!(matches!(result, HelperRun::Match));
}

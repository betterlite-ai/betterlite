#![cfg(test)]
use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::helpers::{HelperRun, run_case};
use rstest::rstest;
use std::fs;
use std::path::PathBuf;

#[rstest]
fn upstream_auth_cases_agree(
    #[base_dir = "../../.."]
    #[files("cases/helpers/mcp-upstream-auth/fixtures/*.yaml")]
    path: PathBuf,
) {
    let source = fs::read_to_string(path).unwrap();
    let case: HelperCase = serde_saphyr::from_str(&source).unwrap();
    // Cold LiteLLM startup per call makes large fixtures exceed the CI test timeout.
    assert!(case.calls.len() < 32);
    assert!(matches!(
        run_case(&[crate::GROUP], &case, false).unwrap(),
        HelperRun::Match
    ));
}

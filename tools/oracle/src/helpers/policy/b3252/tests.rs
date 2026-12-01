#![cfg(test)]

use std::fs;
use std::path::Path;

use betterlite_oracle_runner::case::helper::{HelperCase, validate_helper};
use betterlite_oracle_runner::helpers::{HelperRun, ORACLE_DIR, run_case};

#[test]
fn replays_the_policy_template_enrichment_cases() {
    let directory = Path::new(ORACLE_DIR).join("cases/helpers/policy-templates");
    let mut matched = 0_u32;
    for entry in fs::read_dir(&directory).expect("the policy template cases should exist") {
        let path = entry.expect("a case file").path();
        let source = fs::read_to_string(&path).expect("a case should be readable");
        let case: HelperCase = serde_saphyr::from_str(&source).expect("a case should parse");
        validate_helper(&path, &case).expect("the case should be valid");
        assert_eq!(case.call.operation, "b3252", "{}", path.display());
        match run_case(&[crate::GROUP], &case, false).expect("the case should run") {
            HelperRun::Match => matched += 1,
            HelperRun::Difference => panic!("{} does not match LiteLLM", path.display()),
        }
    }
    assert_eq!(matched, 9);
}

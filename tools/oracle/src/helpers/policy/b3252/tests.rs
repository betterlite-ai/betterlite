#![cfg(test)]

use std::fs;
use std::path::{Path, PathBuf};

use betterlite_oracle_runner::case::helper::{HelperCase, validate_helper};
use betterlite_oracle_runner::helpers::{HelperRun, ORACLE_DIR, run_case};

#[test]
fn replays_the_policy_template_enrichment_cases() {
    let directory = Path::new(ORACLE_DIR).join("cases/helpers/policy-templates");
    let runs: Vec<(PathBuf, HelperRun)> = fs::read_dir(&directory)
        .expect("the policy template cases should exist")
        .map(|entry| {
            let path = entry.expect("a case file").path();
            let source = fs::read_to_string(&path).expect("a case should be readable");
            let case: HelperCase = serde_saphyr::from_str(&source).expect("a case should parse");
            validate_helper(&path, &case).expect("the case should be valid");
            assert_eq!(case.call.operation, "b3252", "{}", path.display());
            let run = run_case(&[crate::GROUP], &case, false).expect("the case should run");
            (path, run)
        })
        .collect();
    let differences: Vec<&Path> = runs
        .iter()
        .filter(|(_, run)| matches!(run, HelperRun::Difference))
        .map(|(path, _)| path.as_path())
        .collect();
    assert!(
        differences.is_empty(),
        "these cases do not match LiteLLM: {differences:?}"
    );
    assert_eq!(runs.len(), 9);
}

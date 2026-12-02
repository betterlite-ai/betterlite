#![cfg(test)]

use std::fs;
use std::path::Path;

use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::helpers::{HelperRun, ORACLE_DIR, run_case};

#[test]
fn request_intake_helper_cases_match() {
    let folder = Path::new(ORACLE_DIR).join("cases/api/request-intake");
    let names = [
        "forged-controls.yaml",
        "final-handoff-order.yaml",
        "principal-budget-projection.yaml",
        "provider-auth-forwarding.yaml",
        "query-version-and-cache.yaml",
        "snapshot-and-metadata-order.yaml",
        "turn-off-logging-and-agentic-drop.yaml",
    ];
    for name in names {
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
}

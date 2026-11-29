#![cfg(test)]

use std::fs;
use std::path::{Path, PathBuf};

use betterlite_oracle_runner::case::helper::{HelperCase, check_helper_calls, validate_helper};
use betterlite_oracle_runner::helpers::ORACLE_DIR;
use rstest::rstest;
use serde_json::{Value, json};

use super::input::Input;
use super::ops::reports;

const PROOF_MAIN: &str = "3e7b1df004bfda7c8bcb86daca85f2ba3edb47214aec5b26f081b80433cedce2";
const PROOF_WORKED: &str = "5e2bbdb7592fc8ba4c214ab0fcb4cdbaf7a56d569427820a457dcc30e7888fd9";
const PROOF_NON_ASCII: &str = "97d3a5811662bbcbf8be14d3be5c1e0a6f3b90a4aeb5cdf7a900863ab5201d8e";
const MISMATCH: &str = "The browser account does not match the selected credential owner.";

fn cases(folder: &str) -> Vec<(PathBuf, HelperCase)> {
    let mut paths: Vec<PathBuf> = fs::read_dir(Path::new(ORACLE_DIR).join(folder))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let source = fs::read_to_string(&path).unwrap();
            let case: HelperCase = serde_saphyr::from_str(&source).unwrap();
            (path, case)
        })
        .collect()
}

fn seed_cases() -> Vec<(PathBuf, HelperCase)> {
    let mut seeds = cases("fuzz/corpus/helper_case");
    seeds.retain(|(path, _case)| seed_name(path));
    seeds
}

fn seed_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("mcp-oauth-identity-binding-"))
}

fn check_case(path: &Path, case: &HelperCase) -> Result<(), String> {
    validate_helper(path, case).map_err(|error| error.to_string())?;
    if case.call.operation != "b4659" {
        return Err(format!(
            "{} names {} instead of b4659",
            path.display(),
            case.call.operation
        ));
    }
    check_helper_calls(path, case, &[crate::GROUP]).map_err(|error| error.to_string())
}

#[rstest]
fn every_oracle_case_decodes_into_the_helper_input(
    #[base_dir = "../../.."]
    #[files("cases/helpers/mcp-oauth-identity-binding/*.yaml")]
    path: PathBuf,
) {
    let source = fs::read_to_string(&path).unwrap();
    let case: HelperCase = serde_saphyr::from_str(&source).unwrap();
    check_case(&path, &case).unwrap();
}

#[test]
fn every_helper_seed_decodes_into_the_helper_input() {
    let seeds = seed_cases();
    assert!(!seeds.is_empty(), "the b4659 seed corpus is present");
    let problems: Vec<String> = seeds
        .iter()
        .filter_map(|(path, case)| check_case(path, case).err())
        .collect();
    assert!(problems.is_empty(), "{problems:?}");
}

fn case(name: &str) -> HelperCase {
    let path = Path::new(ORACLE_DIR)
        .join("cases/helpers/mcp-oauth-identity-binding")
        .join(name);
    let source = fs::read_to_string(&path).unwrap();
    serde_saphyr::from_str(&source).unwrap()
}

fn report(name: &str) -> Value {
    let case = case(name);
    let input: Input = serde_json::from_value(case.call.input).unwrap();
    reports(&input).unwrap()
}

#[test]
fn the_proof_cases_hash_the_expected_text() {
    assert_eq!(report("proof-ascii-ids.yaml")["proof"], json!(PROOF_MAIN));
    assert_eq!(
        report("proof-null-jwks-url-and-user-id-field.yaml")["proof"],
        json!(PROOF_WORKED)
    );
    assert_eq!(
        report("proof-non-ascii-and-astral.yaml")["proof"],
        json!(PROOF_NON_ASCII)
    );
}

#[test]
fn the_stored_proof_cases_answer_whether_the_proof_is_current() {
    assert_eq!(
        report("match-stored-proof-equal.yaml")["matched"],
        json!(true)
    );
    assert_eq!(
        report("match-stored-proof-other-user.yaml")["matched"],
        json!(false)
    );
    assert_eq!(
        report("match-no-caller-principal.yaml")["matched"],
        json!(false)
    );
}

#[test]
fn an_enforced_match_reports_the_proof() {
    let answer = report("enforce-success-rs256.yaml");
    assert_eq!(answer["proof"], json!(PROOF_MAIN));
    assert_eq!(answer["denial"], json!(null));
    let es256 = report("enforce-success-es256.yaml");
    assert_eq!(es256["proof"], json!(PROOF_MAIN));
}

#[test]
fn an_enforced_mismatch_reports_the_403_detail() {
    let answer = report("enforce-mismatch-403.yaml");
    assert_eq!(answer["proof"], json!(null));
    assert_eq!(answer["denial"]["status"], json!(403_i32));
    assert_eq!(answer["denial"]["error"], json!("oauth_principal_mismatch"));
    assert_eq!(answer["denial"]["error_description"], json!(MISMATCH));
    assert_eq!(answer["denial"]["server_id"], json!("srv"));
    assert_eq!(answer["denial"]["credential_owner"], json!("caller"));
    assert_eq!(answer["denial"]["credential_stored"], json!(false));
}

#[test]
fn a_refresh_grant_reports_the_stored_proof() {
    let answer = report("enforce-refresh-stored-token-match.yaml");
    assert_eq!(answer["proof"], json!(PROOF_MAIN));
    assert_eq!(answer["denial"], json!(null));
}

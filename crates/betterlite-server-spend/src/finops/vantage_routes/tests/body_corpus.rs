#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use super::body::decode_vantage_body;

#[rstest]
fn replays_the_vantage_body_corpus(#[files("fuzz/corpus/vantage_body/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_vantage_body(&bytes));
}

#[test]
fn replays_a_corpus_body_with_a_missing_credential() {
    let bytes = fs::read("fuzz/corpus/vantage_body/missing-credential.json").unwrap();
    let issues = decode_vantage_body(&bytes);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(issues[0].msg, "Field required");
}

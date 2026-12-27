#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use super::validate_update_fields;

#[rstest]
fn replays_the_mcp_update_fields_corpus(#[files("fuzz/corpus/mcp_update_fields/*")] seed: PathBuf) {
    let bytes = fs::read(&seed).unwrap();
    let result = validate_update_fields(&bytes);
    let name = seed.file_name().unwrap().to_str().unwrap();
    if name.starts_with("valid-") {
        result.unwrap();
    } else {
        result.unwrap_err();
    }
}

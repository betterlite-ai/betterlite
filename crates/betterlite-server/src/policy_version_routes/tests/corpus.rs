use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::policy_version_routes::request::{decode_version_create, decode_version_status};

#[rstest]
fn replays_the_policy_version_request_corpus(
    #[files("fuzz/corpus/policy_version_request/*")] path: PathBuf,
) {
    let bytes = fs::read(path).unwrap();
    drop(decode_version_create(&bytes));
    drop(decode_version_status(&bytes));
}

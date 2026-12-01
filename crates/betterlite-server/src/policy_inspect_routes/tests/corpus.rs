use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::policy_inspect_routes::request::{
    decode_match_context, decode_resolve_request, decode_validate_request,
};

#[rstest]
fn replays_the_inspect_request_corpus(#[files("fuzz/corpus/inspect_request/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_validate_request(&bytes));
    drop(decode_resolve_request(&bytes));
    drop(decode_match_context(&bytes));
}

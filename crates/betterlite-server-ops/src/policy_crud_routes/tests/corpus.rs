use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::policy_crud_routes::request::{
    decode_attachment_create, decode_policy_create, decode_policy_update,
};

#[rstest]
fn replays_the_policy_crud_request_corpus(
    #[files("fuzz/corpus/policy_crud_request/*")] path: PathBuf,
) {
    let bytes = fs::read(path).expect("a corpus file");
    drop(decode_policy_create(&bytes));
    drop(decode_policy_update(&bytes));
    drop(decode_attachment_create(&bytes));
}

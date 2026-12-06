use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::allowed_ip_routes::request::decode_allowed_ip_request;

#[rstest]
fn replays_the_allowed_ip_request_corpus(
    #[files("fuzz/corpus/allowed_ip_request/*")] path: PathBuf,
) {
    let bytes = fs::read(path).unwrap();
    drop(decode_allowed_ip_request(&bytes));
}

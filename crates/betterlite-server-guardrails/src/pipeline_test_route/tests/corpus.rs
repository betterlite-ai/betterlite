use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::pipeline_test_route::request::decode_pipeline_test_request;

#[rstest]
fn replays_the_pipeline_test_request_corpus(
    #[files("fuzz/corpus/pipeline_test_request/*")] path: PathBuf,
) {
    let bytes = fs::read(path).expect("corpus input");
    drop(decode_pipeline_test_request(&bytes));
}

use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::model_group_budget::request::decode_access_group_budget;

// every committed seed goes through the decoder, whether it is accepted or refused
#[rstest]
fn replays_the_access_group_budget_corpus(
    #[files("fuzz/corpus/access_group_budget/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).expect("a corpus seed");
    let _decoded = decode_access_group_budget(&bytes);
}

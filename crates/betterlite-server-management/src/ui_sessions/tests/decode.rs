use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::ui_sessions::decode::decode_password_change_request;

#[rstest]
fn replays_the_ui_sessions_corpus(#[files("fuzz/corpus/ui_sessions/*")] path: PathBuf) {
    let bytes = fs::read(&path).expect("a corpus seed is readable");
    let _decoded = decode_password_change_request(&bytes);
}

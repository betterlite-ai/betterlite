use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::ui_settings_routes::decode::decode_ui_settings_patch;

#[rstest]
fn replays_the_ui_settings_patch_corpus(#[files("fuzz/corpus/ui_settings_patch/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_ui_settings_patch(&bytes));
}

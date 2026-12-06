#![cfg(test)]

mod decode;
mod get;
mod patch;
mod support;
mod upload;

use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::ui_theme_routes::fuzz_ui_theme_input;

#[rstest]
fn replays_the_ui_theme_input_corpus(#[files("fuzz/corpus/ui_theme_input/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    fuzz_ui_theme_input(&bytes);
}

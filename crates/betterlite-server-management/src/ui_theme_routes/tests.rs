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
    let _decoded = fuzz_ui_theme_input(&bytes);
}

#[test]
fn the_fuzz_entry_reports_whether_the_theme_decoder_accepted() {
    assert!(fuzz_ui_theme_input(
        br#"j{"logo_url": "https://cdn.example.com/logo.png"}"#
    ));
    assert!(!fuzz_ui_theme_input(br#"j{"logo_url": 5}"#));
}

#[test]
fn the_fuzz_entry_reports_whether_the_logo_decoder_accepted() {
    let body = b"m--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"logo.png\"\r\n\r\nbytes\r\n--b--\r\n";
    assert!(fuzz_ui_theme_input(body));
}

#[test]
fn the_fuzz_entry_reads_a_content_type_line_before_the_body() {
    let input = b"xmultipart/form-data; boundary=b\n--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"logo.png\"\r\n\r\nbytes\r\n--b--\r\n";
    assert!(fuzz_ui_theme_input(input));
}

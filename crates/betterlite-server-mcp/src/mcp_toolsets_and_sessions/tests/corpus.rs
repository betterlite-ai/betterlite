#![cfg(test)]

use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::mcp_toolsets_and_sessions::models::decode_selectors;

#[rstest]
fn replays_the_mcp_session_selectors_corpus(
    #[files("fuzz/corpus/mcp_session_selectors/*")] path: PathBuf,
) {
    let text = fs::read_to_string(&path).expect("a corpus seed is valid UTF-8");
    let accepted = decode_selectors(&text).is_ok();
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return;
    };
    assert_eq!(accepted, name.starts_with("accepted-"), "{name}");
}

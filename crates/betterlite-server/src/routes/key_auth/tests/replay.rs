use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::auth::auth_route_patterns::key_auth::{
    is_form_content_type, websocket_key_from_sources,
};

#[rstest]
fn websocket_replays_the_key_auth_corpus(#[files("fuzz/corpus/websocket_key/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("a corpus seed is readable");
    let seed = bytes.as_slice();
    drop(websocket_key_from_sources(Some(seed), None, None));
    drop(websocket_key_from_sources(None, Some(seed), None));
    drop(websocket_key_from_sources(None, None, Some(seed)));
    drop(websocket_key_from_sources(
        Some(b""),
        Some(seed),
        Some(seed),
    ));
    drop(websocket_key_from_sources(Some(b""), Some(b""), Some(seed)));
}

#[rstest]
fn websocket_replays_the_content_type_corpus(
    #[files("fuzz/corpus/websocket_content_type/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).expect("a corpus seed is readable");
    let stem = path
        .file_stem()
        .and_then(OsStr::to_str)
        .expect("the corpus seed has a UTF-8 name");
    let form = is_form_content_type(bytes.as_slice());
    if stem.starts_with("form-") {
        assert!(form, "{stem} is a form media type");
    }
    if stem.starts_with("not-form-") {
        assert!(!form, "{stem} is not a form media type");
    }
}

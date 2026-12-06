#![cfg(test)]

use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use betterlite_models::cloudzero_endpoints::{
    CloudZeroExportRequest, CloudZeroInitRequest, CloudZeroSettingsUpdate,
};
use rstest::rstest;

use super::body::decode_body;

#[rstest]
fn replays_the_cloudzero_body_corpus(#[files("fuzz/corpus/cloudzero_body/*")] path: PathBuf) {
    let raw = fs::read(&path).expect("a corpus file");
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return;
    };
    let accepted = if name.contains("init") {
        decode_body::<CloudZeroInitRequest>(&raw).is_ok()
    } else if name.contains("export") {
        decode_body::<CloudZeroExportRequest>(&raw).is_ok()
    } else {
        decode_body::<CloudZeroSettingsUpdate>(&raw).is_ok()
    };
    assert_eq!(accepted, name.starts_with("accepted-"), "{name}");
}

#![cfg(test)]

use betterlite_server_inference::router_preview_validation as preview;
use rstest::rstest;
use std::{fs, path::PathBuf};

#[path = "../../../../betterlite-server-inference/src/router_preview_validation/tests/checks.rs"]
mod checks;

#[rstest]
fn replays_the_preview_config_corpus(#[files("fuzz/corpus/preview_config/*")] path: PathBuf) {
    let result = super::preview_config(&fs::read(&path).unwrap());
    if path.ends_with("router-preview-validation-valid.json") {
        result.unwrap();
        return;
    }
    if path.ends_with("router-preview-validation-invalid.json") {
        assert!(matches!(result, Err(preview::error::PreviewError::Body(_))));
    }
}

#[test]
fn router_preview_validation_boundaries() {
    super::preview_config(b"!").unwrap_err();
    super::preview_config(br#"{"complexity_router_config":{}}"#).unwrap();
}

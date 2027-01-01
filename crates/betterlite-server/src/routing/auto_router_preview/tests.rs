#![cfg(test)]

use super::route_probe;
use betterlite_server_inference::auto_router_preview::decision::DecisionError as Error;
use betterlite_server_inference::auto_router_preview::saved;
use betterlite_server_inference::router_preview_validation::{self, error::PreviewError};
use rstest::rstest;
use std::{fs, path::PathBuf};

#[path = "../../../../betterlite-server-inference/src/auto_router_preview/tests.rs"]
mod requests;

#[rstest]
fn replays_the_route_probe_corpus(#[files("fuzz/corpus/route_probe/*")] path: PathBuf) {
    let result = route_probe(&fs::read(&path).unwrap());
    if path.ends_with("auto-router-preview-valid.json") {
        result.unwrap();
    } else if path.ends_with("auto-router-preview-invalid.json") {
        result.unwrap_err();
    }
}

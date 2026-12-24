#![cfg(test)]

use betterlite_server_inference::router_preview_validation as preview;
use std::{fs, path::Path};

#[path = "../../../../betterlite-server-inference/src/router_preview_validation/tests/checks.rs"]
mod checks;

#[test]
fn replays_the_preview_config_corpus() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/preview_config");
    for entry in fs::read_dir(path).unwrap() {
        let _result = super::preview_config(&fs::read(entry.unwrap().path()).unwrap());
    }
}

#[test]
fn router_preview_validation_boundaries() {
    super::preview_config(b"!").unwrap_err();
    super::preview_config(br#"{"complexity_router_config":{}}"#).unwrap();
}

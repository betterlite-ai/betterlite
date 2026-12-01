#![cfg(test)]

mod support;

mod assembly_route;
mod fal_route;
mod tinyfish_body;
mod tinyfish_gate;
mod tinyfish_route;
mod tinyfish_timeout;

use std::collections::BTreeSet;
use std::fs::{read, read_dir};
use std::path::PathBuf;

use crate::passthrough_saas_routes::tinyfish::tinyfish_body_fields;

#[test]
fn replays_corpus() {
    let seeds = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/tinyfish_body_fields");
    let decoded: Vec<Option<BTreeSet<String>>> = read_dir(seeds)
        .expect("the corpus directory exists")
        .map(|entry| {
            let bytes = read(entry.expect("an entry is readable").path()).expect("a seed reads");
            tinyfish_body_fields("application/json", &bytes)
        })
        .collect();
    assert!(decoded.iter().filter(|fields| fields.is_some()).count() >= 5);
    assert!(decoded.iter().filter(|fields| fields.is_none()).count() >= 2);
}

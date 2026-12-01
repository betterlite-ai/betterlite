#![cfg(test)]

mod create;
mod hooks;
mod list;
mod retrieve;
mod support;

use std::fs;
use std::path::PathBuf;

use betterlite_core::api::api_boundaries::ApiLimits;

use super::body::decode_fine_tuning_create;

#[test]
fn replays_corpus() {
    let seeds = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/fine_tuning_create");
    let replayed = fs::read_dir(seeds)
        .unwrap()
        .map(|entry| {
            let seed = fs::read(entry.unwrap().path()).unwrap();
            drop(decode_fine_tuning_create(&seed, &ApiLimits::default()));
        })
        .count();
    assert!(replayed >= 7);
}

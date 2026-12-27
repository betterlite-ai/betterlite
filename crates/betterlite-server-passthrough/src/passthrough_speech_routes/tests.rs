#![cfg(test)]

use std::fs;
use std::path::Path;

use super::azure::azure_speech_clean_path;
use super::testing::clean_path_holds;

mod azure_base_url;
mod azure_forward;
mod azure_guard;
mod azure_path;
mod route_table;
mod support;
mod transcribe_checks;
mod transcribe_policy;
mod transcribe_sdk;
mod transcribe_signing;

#[test]
fn replays_corpus() {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/azure_speech_clean_path");
    let seeds: Vec<String> = fs::read_dir(corpus)
        .expect("the corpus folder reads")
        .map(|entry| {
            fs::read_to_string(entry.expect("the entry reads").path()).expect("the seed reads")
        })
        .collect();
    let broken: Vec<&String> = seeds
        .iter()
        .filter(|seed| !clean_path_holds(&azure_speech_clean_path(seed)))
        .collect();
    assert!(seeds.len() >= 6);
    assert_eq!(broken, Vec::<&String>::new());
}

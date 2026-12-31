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

// the mounting crate's fuzz target keeps its own corpus beside this crate's
#[test]
fn replays_corpus() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let folders = [
        manifest.join("fuzz/corpus/azure_speech_clean_path"),
        manifest.join("../betterlite-server/fuzz/corpus/azure_speech_clean_path"),
    ];
    let mut seeds: Vec<String> = Vec::new();
    for folder in folders {
        let entries = fs::read_dir(folder).expect("the corpus folder reads");
        seeds.extend(entries.map(|entry| {
            fs::read_to_string(entry.expect("the entry reads").path()).expect("the seed reads")
        }));
    }
    let broken: Vec<&String> = seeds
        .iter()
        .filter(|seed| !clean_path_holds(&azure_speech_clean_path(seed)))
        .collect();
    assert!(seeds.len() >= 13);
    assert_eq!(broken, Vec::<&String>::new());
}

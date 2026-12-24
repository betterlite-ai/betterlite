#![cfg(test)]

use std::fs;
use std::path::Path;

use crate::api::api_boundaries::ApiLimits;

use super::first_record::decode_file_first_record;

mod first_record;
mod policy;
mod route;
mod scan;
mod support;

#[test]
fn replays_first_record_corpus() {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/file_first_record");
    let replayed = fs::read_dir(corpus)
        .unwrap()
        .map(|entry| fs::read(entry.unwrap().path()).unwrap())
        .map(|bytes| drop(decode_file_first_record(&bytes, &ApiLimits::default())))
        .count();
    assert!(replayed >= 8);
}

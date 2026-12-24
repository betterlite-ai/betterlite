#![cfg(test)]

use std::fs;
use std::path::Path;

use betterlite_oracle_runner::mock::MAX_BODY;

use crate::OracleError;
use crate::case::{HttpCase, decode_case};

// a committed seed goes through the production case decoder, as its fuzz target does
pub(crate) fn decode_corpus_case(folder: &str, file: &str) -> Result<HttpCase, OracleError> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz/corpus")
        .join(folder)
        .join(format!("{file}.yaml"));
    let bytes = fs::read(&path).map_err(|source| OracleError::Filesystem {
        path: path.clone(),
        source,
    })?;
    decode_case(&path, &bytes)
}

// every committed seed stays inside the fuzz target's byte bound and decodes without a panic
pub(crate) fn replay_case_corpus(folder: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz/corpus")
        .join(folder);
    let mut entries = fs::read_dir(root).unwrap().peekable();
    assert!(entries.peek().is_some());
    for entry in entries {
        let path = entry.unwrap().path();
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.len() <= MAX_BODY);
        let _result = decode_case(&path, &bytes);
    }
}

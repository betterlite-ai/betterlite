#![cfg(test)]

use std::{fs, path::PathBuf};

use rstest::rstest;

use super::decode_custom_output;
use crate::legacy_dispatch::error::LegacyError;

#[test]
fn decode_custom_output_reads_the_first_text_output() {
    let body = br#"{"data":[{"prompt":"The capital of France is P","output":["The capital of France is PARIS.","second"]}],"message":"ok"}"#;
    assert_eq!(
        decode_custom_output(body).unwrap(),
        "The capital of France is PARIS."
    );
    let empty = br#"{"data":[{"output":[]}]}"#;
    assert!(matches!(
        decode_custom_output(empty),
        Err(LegacyError::CustomOutput)
    ));
    let number = br#"{"data":[{"output":[7]}]}"#;
    assert!(matches!(
        decode_custom_output(number),
        Err(LegacyError::CustomOutput)
    ));
    let no_data = br#"{"output":["x"]}"#;
    assert!(matches!(
        decode_custom_output(no_data),
        Err(LegacyError::CustomOutput)
    ));
    let array_root = b"[]";
    assert!(matches!(
        decode_custom_output(array_root),
        Err(LegacyError::CustomOutput)
    ));
    let invalid = b"\xff";
    assert!(matches!(
        decode_custom_output(invalid),
        Err(LegacyError::Reply { .. })
    ));
}

// The fuzzer's seed files: every named shape decodes to its text or the error LiteLLM raises
#[rstest]
fn replays_custom_output(#[files("fuzz/corpus/custom_output/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let name = path.file_stem().unwrap().to_str().unwrap();
    match name {
        "first-output" => assert_eq!(
            decode_custom_output(&bytes).unwrap(),
            "The capital of France is PARIS."
        ),
        "multiple-data" => assert_eq!(decode_custom_output(&bytes).unwrap(), "a"),
        "empty-output" | "number-output" | "missing-data" | "data-not-array"
        | "output-not-array" | "empty-data" | "null-output" | "array-root" | "message-only" => {
            assert!(matches!(
                decode_custom_output(&bytes),
                Err(LegacyError::CustomOutput)
            ));
        }
        "invalid-json" => assert!(matches!(
            decode_custom_output(&bytes),
            Err(LegacyError::Reply { .. })
        )),
        other => panic!("unknown custom_output seed {other}"),
    }
}

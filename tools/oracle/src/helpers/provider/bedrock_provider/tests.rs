#![cfg(test)]

use super::{Input, Provider};
use betterlite_oracle_runner::case::helper::parse_helper_case;
use betterlite_oracle_runner::helpers::ORACLE_DIR;
use serde_json::error::Category;
use std::fs;
use std::path::Path;

#[test]
fn helper_seeds_select_bedrock_provider() {
    let directory = Path::new(ORACLE_DIR).join("fuzz/corpus/helper_case");
    let providers = ["legacy", "messages"].map(|kind| {
        let path = directory.join(format!("bedrock_provider_{kind}"));
        let source = fs::read_to_string(&path).unwrap();
        let seed = parse_helper_case(&path, &source).unwrap();
        assert_eq!(seed.call.operation, "bedrock_provider");
        let input: Input = serde_json::from_value(seed.call.input).unwrap();
        assert!(
            seed.calls
                .iter()
                .all(|other| other.operation == seed.call.operation)
        );
        input.provider
    });
    assert_eq!(providers, [Provider::Legacy, Provider::Messages]);
}

#[test]
fn rejects_unknown_provider() {
    let unknown = r#"{"model":"test","provider":"bedrok","params":{},"drops":[]}"#;
    let error = serde_json::from_str::<Input>(unknown).unwrap_err();
    assert_eq!(error.classify(), Category::Data);
}

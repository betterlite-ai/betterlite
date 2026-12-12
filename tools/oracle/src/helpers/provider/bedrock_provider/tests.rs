#![cfg(test)]
use betterlite_oracle_runner::case::helper::{HelperCase, validate_helper};
use betterlite_oracle_runner::helpers::ORACLE_DIR;
use std::fs;
use std::path::Path;

#[test]
fn helper_seeds_select_bedrock_provider() {
    let directory = Path::new(ORACLE_DIR).join("fuzz/corpus/helper_case");
    let mut matched = false;
    for item in fs::read_dir(directory).unwrap() {
        let seed = item.unwrap();
        if seed
            .file_name()
            .to_string_lossy()
            .starts_with("bedrock_provider")
        {
            let contents = fs::read_to_string(seed.path()).unwrap();
            let parsed: HelperCase = serde_saphyr::from_str(&contents).unwrap();
            validate_helper(&seed.path(), &parsed).unwrap();
            assert_eq!(parsed.call.operation, "bedrock_provider");
            matched = true;
        }
    }
    assert!(matched);
}

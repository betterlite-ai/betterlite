#![cfg(test)]

use super::Op;
use betterlite_oracle_helper_api::helper::Helper as _;
use betterlite_oracle_runner::case::helper::parse_helper_case;
use betterlite_oracle_runner::helpers::ORACLE_DIR;
use std::fs;
use std::path::Path;

#[test]
fn helper_seeds_select_bedrock_moonshot() {
    let dir = Path::new(ORACLE_DIR).join("fuzz/corpus/helper_case");
    let mut seeds = fs::read_dir(dir)
        .unwrap()
        .map(Result::unwrap)
        .filter(|file| {
            file.file_name()
                .to_str()
                .unwrap()
                .starts_with("bedrock_moonshot")
        })
        .peekable();
    assert!(seeds.peek().is_some());
    assert!(seeds.all(|file| {
        let path = file.path();
        let case = parse_helper_case(&path, &fs::read_to_string(&path).unwrap()).unwrap();
        Op::check(&case.call.input).unwrap();
        case.call.operation == "bedrock_moonshot"
    }));
}

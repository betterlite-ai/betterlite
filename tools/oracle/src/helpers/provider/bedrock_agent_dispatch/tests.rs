#![cfg(test)]

use crate::GROUP;
use betterlite_oracle_runner::case::helper::{check_helper_calls, parse_helper_case};
use betterlite_oracle_runner::helpers::ORACLE_DIR;
use std::{fs, iter, path::Path};

#[test]
fn helper_seeds_select_bedrock_agent_dispatch() {
    let root = Path::new(ORACLE_DIR).join("fuzz/corpus/helper_case");
    let paths = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path());
    let mut seeds = paths
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("bedrock_agent_dispatch"))
        })
        .peekable();
    assert!(seeds.peek().is_some());
    assert!(seeds.all(|path| {
        let case = parse_helper_case(&path, &fs::read_to_string(&path).unwrap()).unwrap();
        check_helper_calls(&path, &case, &[GROUP]).unwrap();
        iter::once(&case.call)
            .chain(&case.calls)
            .all(|call| call.operation == "bedrock_agent_dispatch")
    }));
}

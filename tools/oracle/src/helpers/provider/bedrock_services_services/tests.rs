#![cfg(test)]
use crate::GROUP;
use betterlite_oracle_runner::{case::helper::parse_helper_case, helpers::ORACLE_DIR};
use std::{fs, path::Path};

#[test]
fn helper_seeds_select_bedrock_services_services() {
    let name = "bedrock_services_services";
    let directory = fs::read_dir(Path::new(ORACLE_DIR).join("fuzz/corpus/helper_case")).unwrap();
    let mut seeds = directory
        .map(|entry| entry.unwrap())
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|file| file.starts_with(name))
        })
        .peekable();
    assert!(seeds.peek().is_some());
    seeds.for_each(|entry| {
        let path = entry.path();
        let parsed = parse_helper_case(&path, &fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.call.operation, name);
        assert_eq!((GROUP.check)(name, &parsed.call.input), Some(Ok(())));
    });
}

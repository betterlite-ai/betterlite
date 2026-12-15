#![cfg(test)]

use betterlite_server_ops::attachment_impact::request::decode_impact_request;
use betterlite_server_ops::template_preview::request::decode_template_test;
use std::{fs, path::Path};

#[test]
fn replays_the_preview_request_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/preview_request");
    assert!(replay(&root) > 0);
}

fn replay(root: &Path) -> usize {
    let mut count = 0_usize;
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let data = fs::read(&path).unwrap();
        let impact = decode_impact_request(&data);
        let template = decode_template_test(&data);
        if path
            .file_stem()
            .unwrap()
            .as_encoded_bytes()
            .starts_with(b"invalid-")
        {
            impact.unwrap_err();
            template.unwrap_err();
        } else if path.file_name().unwrap() == "both" {
            assert_eq!(impact.unwrap().policy_name, "p");
            assert_eq!(template.unwrap().text, "sample");
        }
        count = count.saturating_add(1);
    }
    count
}

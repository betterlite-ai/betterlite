#![cfg(test)]

use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::helpers::ORACLE_DIR;
use std::fs;
use std::path::Path;

#[test]
fn tagged_ocr_seeds() {
    let root = Path::new(ORACLE_DIR).join("fuzz/corpus/helper_case");
    let count = fs::read_dir(root)
        .unwrap()
        .map(Result::unwrap)
        .filter(|file| {
            file.file_name()
                .to_str()
                .unwrap()
                .starts_with("mistral_ocr_translation-")
        })
        .fold(0_usize, |count, file| {
            let case: HelperCase = serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            assert_eq!(case.call.operation, "mistral_ocr_translation");
            case.call.check(&[crate::GROUP]).unwrap();
            count.saturating_add(1)
        });
    assert!(count > 0);
}

use std::fs;
use std::io;
use std::path::Path;

use crate::tag_writes::decode::decode_tag_request;

#[test]
fn replays_the_tag_request_corpus() {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/tag_request");
    let mut seen = 0_u32;
    fs::read_dir(corpus)
        .unwrap()
        .try_for_each(|entry| {
            let path = entry?.path();
            let bytes = fs::read(&path)?;
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            let outcome = decode_tag_request(&bytes);
            let expected_ok = !name.starts_with("invalid-");
            assert_eq!(outcome.is_ok(), expected_ok, "{name}");
            if name.starts_with("null-budget-duration") {
                let request = outcome.as_ref().unwrap();
                assert_eq!(request.budget_duration, None);
                assert!(request.supplied.contains("budget_duration"), "{name}");
            }
            if name.starts_with("omitted-budget-duration") {
                let request = outcome.as_ref().unwrap();
                assert_eq!(request.budget_duration, None);
                assert!(!request.supplied.contains("budget_duration"), "{name}");
            }
            seen = seen.saturating_add(1);
            Ok::<(), io::Error>(())
        })
        .unwrap();
    assert!(seen >= 4, "expected committed seeds, found {seen}");
}

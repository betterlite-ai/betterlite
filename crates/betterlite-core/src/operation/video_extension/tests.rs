#![cfg(test)]

use super::Extension;
use rstest::rstest;

#[rstest]
#[case::string("005")]
#[case::no_validation("later")]
fn video_entry_behavior(#[case] seconds: &str) {
    let input =
        format!(r#"{{"seconds":"{seconds}","video_id":"v","prompt":"go","model":"cinema"}}"#);
    let args: Extension = serde_json::from_str(&input).unwrap();
    assert_eq!(args.seconds, seconds);
    assert!(args.common.kwargs.contains_key("model"));
    assert!(!args.common.kwargs.contains_key("seconds"));
}

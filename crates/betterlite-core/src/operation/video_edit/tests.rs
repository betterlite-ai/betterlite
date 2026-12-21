#![cfg(test)]

use super::Arguments;
use rstest::rstest;

#[rstest]
#[case::edit_seconds_are_loose(r#"{"video_id":"v","prompt":"","seconds":"5"}"#)]
#[case::defaults(r#"{"video_id":"v","prompt":"paint","timeout":null}"#)]
fn video_entry_behavior(#[case] data: &str) {
    let args: Arguments = serde_json::from_str(data).unwrap();
    assert_eq!(args.video_id, "v");
    assert_eq!(args.timeout, None);
    assert_eq!(
        args.kwargs.contains_key("seconds"),
        data.contains("seconds")
    );
    assert!(!args.kwargs.contains_key("prompt"));
}

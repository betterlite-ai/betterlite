use rstest::rstest;

use crate::passthrough_speech_routes::azure::azure_speech_clean_path;

#[rstest]
#[case::plain("speech/recognition/v1", "/speech/recognition/v1")]
#[case::empty("", "/")]
#[case::only_slash("/", "/")]
#[case::query("speech/v1?language=en-US", "/speech/v1")]
#[case::fragment("speech/v1#part", "/speech/v1")]
#[case::dot_segments("speech/./a/../b", "/speech/b")]
#[case::encoded_dots("speech/%2e%2e/speechtotext/v3.2/x", "/speechtotext/v3.2/x")]
#[case::above_root("../../speech/v1", "/speech/v1")]
#[case::repeated_slashes("//speech///v1", "/speech/v1")]
#[case::trailing_slash("speechtotext/v3.2/", "/speechtotext/v3.2/")]
#[case::dot_before_slash("speech/v1/./", "/speech/v1/")]
#[case::encoded_question("speech/a%3Fb", "/speech/a?b")]
#[case::invalid_utf8("speech/%ff", "/speech/\u{fffd}")]
fn the_path_is_cleaned(#[case] endpoint: &str, #[case] expected: &str) {
    assert_eq!(azure_speech_clean_path(endpoint), expected);
}

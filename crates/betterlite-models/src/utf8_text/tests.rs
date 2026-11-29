#![cfg(test)]

use rstest::rstest;

use super::decode_replacing_invalid;

#[rstest]
#[case::plain(b"abc", "abc")]
#[case::empty(b"", "")]
#[case::unicode("\u{e9}\u{2713}".as_bytes(), "\u{e9}\u{2713}")]
#[case::complete_sequence(b"\xe2\x82\xac", "\u{20ac}")]
#[case::lone_invalid_byte(b"a\xffb", "a\u{fffd}b")]
#[case::truncated_sequence(b"a\xe2\x82", "a\u{fffd}")]
#[case::bad_continuation(b"\xe2\x28\xa1", "\u{fffd}(\u{fffd}")]
#[case::overlong(b"\xc0\xaf", "\u{fffd}\u{fffd}")]
#[case::surrogate(b"\xed\xa0\x80", "\u{fffd}\u{fffd}\u{fffd}")]
#[case::above_max(b"\xf4\x90\x80\x80", "\u{fffd}\u{fffd}\u{fffd}\u{fffd}")]
#[case::bom_is_kept(b"\xef\xbb\xbfx", "\u{feff}x")]
fn decode_replacing_invalid_follows_python(#[case] bytes: &[u8], #[case] expected: &str) {
    assert_eq!(decode_replacing_invalid(bytes), expected);
}

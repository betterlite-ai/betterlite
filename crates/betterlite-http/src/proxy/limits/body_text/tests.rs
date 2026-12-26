#![cfg(test)]

use http::header::{CONTENT_TYPE, HeaderName};
use http::{HeaderMap, HeaderValue};
use rstest::rstest;

use super::{DecodeError, HeaderEncoding, body_text, decode_value, header_encoding};

fn text(content_type: Option<&str>, bytes: &[u8]) -> String {
    let mut headers = HeaderMap::new();
    if let Some(value) = content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_str(value).unwrap());
    }
    body_text(&headers, bytes).unwrap()
}

fn headers_with(name: HeaderName, value: &[u8]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(name, HeaderValue::from_bytes(value).unwrap());
    headers
}

#[test]
fn text_without_a_content_type_decodes_utf8() {
    assert_eq!(text(None, b"h\xc3\xa9llo"), "h\u{e9}llo");
}

#[test]
fn text_declared_charset_decodes_the_bytes() {
    assert_eq!(
        text(Some("text/plain; charset=windows-1252"), &[0x80]),
        "\u{20ac}"
    );
}

#[test]
fn text_quoted_and_uppercase_charset_is_read() {
    assert_eq!(
        text(Some(r#"text/plain; charset="UTF-8""#), b"h\xc3\xa9llo"),
        "h\u{e9}llo"
    );
    assert_eq!(
        text(Some(r#"text/plain; charset="windows-1252""#), &[0x80]),
        "\u{20ac}"
    );
}

#[test]
fn text_unknown_charset_falls_back_to_utf8() {
    assert_eq!(
        text(Some("text/plain; charset=x-no-such-codec"), b"h\xc3\xa9llo"),
        "h\u{e9}llo"
    );
}

#[test]
fn text_invalid_bytes_become_the_replacement_character() {
    assert_eq!(text(None, &[0xFF]), "\u{FFFD}");
}

#[test]
fn text_empty_body_is_the_empty_string() {
    assert_eq!(text(Some("text/plain; charset=utf-16"), &[]), "");
}

#[test]
fn text_latin1_label_uses_the_whatwg_windows_1252_codec() {
    assert_eq!(
        text(Some("text/plain; charset=iso-8859-1"), &[0x80]),
        "\u{20ac}"
    );
}

#[test]
fn text_utf16_label_reads_the_byte_order_mark() {
    assert_eq!(
        text(
            Some("text/plain; charset=utf-16"),
            &[0xFF, 0xFE, b'h', 0x00]
        ),
        "h"
    );
}

#[test]
fn text_utf16le_label_keeps_the_byte_order_mark() {
    assert_eq!(
        text(
            Some("text/plain; charset=utf-16le"),
            &[0xFF, 0xFE, b'h', 0x00]
        ),
        "\u{FEFF}h"
    );
}

#[rstest]
#[case::little("utf-32", &[0xff, 0xfe, 0, 0, 0xe9, 0, 0, 0], "\u{e9}")]
#[case::big("UTF-32", &[0, 0, 0xfe, 0xff, 0, 0, 0, 0xe9], "\u{e9}")]
#[case::little_explicit("utf-32-le", &[0xff, 0xfe, 0, 0, 0xe9, 0, 0, 0], "\u{feff}\u{e9}")]
#[case::big_explicit("utf-32-be", &[0, 0, 0xfe, 0xff, 0, 0, 0, 0xe9], "\u{feff}\u{e9}")]
#[case::little_no_mark("utf-32le", &[0, 0xf6, 1, 0], "\u{1f600}")]
#[case::big_no_mark("utf-32be", &[0, 1, 0xf6, 0], "\u{1f600}")]
#[case::mixed_little("utf-32_le", &[0xe9, 0, 0, 0], "\u{e9}")]
#[case::mixed_big("utf_32-be", &[0, 0, 0, 0xe9], "\u{e9}")]
#[case::separators("UTF--32__BE", &[0, 0, 0, 0xe9], "\u{e9}")]
#[case::unknown("utf.32-le", b"abcd", "abcd")]
#[case::empty("utf-32", &[], "")]
#[case::partial("utf-32", &[0xff, 0xfe, 0], "\u{fffd}")]
#[case::mark_only("utf-32", &[0xff, 0xfe, 0, 0], "")]
#[case::invalid("utf-32-le", &[0, 0xd8, 0, 0, b'A', 0, 0, 0, 0, 0, 0x11, 0, 1], "\u{fffd}A\u{fffd}\u{fffd}")]
#[case::dotted_little("UTF.32LE", &[0xe9, 0, 0, 0], "\u{e9}")]
#[case::dotted_big("utf.32be", &[0, 0, 0, 0xe9], "\u{e9}")]
#[case::dotted_generic("utf.32", b"abcd", "abcd")]
#[case::non_ascii("\"utf\u{ad}32\"", b"h\xc3\xa9llo", "h\u{e9}llo")]
#[case::non_ascii_explicit("\"utf\u{ad}32le\"", b"h\xc3\xa9llo", "h\u{e9}llo")]
fn text_utf32(#[case] charset: &str, #[case] bytes: &[u8], #[case] expected: &str) {
    let content_type = format!("text/plain; charset={charset}");
    assert_eq!(text(Some(&content_type), bytes), expected);
}

#[rstest]
#[case::first_unit("utf-32", &[b'A', 0, 0, 0])]
#[case::alias("utf_32", &[0, 0, 0, b'A', 0])]
#[case::compact("utf32", &[0, 0, 0, b'A'])]
#[case::short_name("u32", &[0, 0, 0, b'A'])]
fn utf32_requires_mark(#[case] charset: &str, #[case] bytes: &[u8]) {
    let content_type = format!("text/plain; charset={charset}");
    let headers = headers_with(CONTENT_TYPE, content_type.as_bytes());
    assert!(matches!(
        body_text(&headers, bytes),
        Err(DecodeError::MissingUtf32Bom)
    ));
}

#[test]
fn text_charset_after_a_quoted_parameter_is_read() {
    assert_eq!(
        text(
            Some(r#"multipart/form-data; boundary="a;b"; charset=utf-16"#),
            &[0xFF, 0xFE, b'h', 0x00]
        ),
        "h"
    );
}

#[test]
fn text_escaped_quote_stays_inside_a_quoted_parameter() {
    assert_eq!(
        text(
            Some(r#"text/plain; boundary="a\";b"; charset=windows-1252"#),
            &[0x80]
        ),
        "\u{20ac}"
    );
    assert_eq!(
        text(
            Some(r#"text/plain; boundary="a\""; charset=windows-1252"#),
            &[0x80]
        ),
        "\u{20ac}"
    );
}

#[test]
fn text_backslash_outside_quotes_is_a_plain_character() {
    assert_eq!(
        text(Some(r"text/plain\; charset=windows-1252"), &[0x80]),
        "\u{20ac}"
    );
}

#[test]
fn text_semicolon_inside_a_quoted_parameter_splits_nothing() {
    assert_eq!(
        text(
            Some(r#"text/plain; x="a; charset=windows-1252 ; y=z""#),
            &[0x80]
        ),
        "\u{FFFD}"
    );
}

#[test]
fn text_empty_charset_falls_back_to_utf8() {
    assert_eq!(
        text(Some("text/plain; charset="), b"h\xc3\xa9llo"),
        "h\u{e9}llo"
    );
}

#[test]
fn text_header_with_an_obs_text_byte_keeps_the_charset() {
    let mut bytes = b"text/plain; charset=windows-1252; x=".to_vec();
    bytes.push(0xFF);
    let headers = headers_with(CONTENT_TYPE, &bytes);
    assert_eq!(body_text(&headers, &[0x80]).unwrap(), "\u{20ac}");
}

#[test]
fn text_header_with_utf8_text_keeps_the_charset() {
    let headers = headers_with(
        CONTENT_TYPE,
        "text/plain; charset=windows-1252; note=h\u{e9}llo".as_bytes(),
    );
    assert_eq!(body_text(&headers, &[0x80]).unwrap(), "\u{20ac}");
}

// httpx picks the header encoding from the whole map, and the value's text is decoded with it.
#[test]
fn text_header_encoding_is_utf8_for_a_non_ascii_value() {
    assert_eq!(
        header_encoding(&headers_with(
            HeaderName::from_static("x-note"),
            "h\u{e9}llo".as_bytes()
        )),
        HeaderEncoding::Utf8
    );
}

#[test]
fn text_header_encoding_is_latin1_for_an_invalid_utf8_value() {
    assert_eq!(
        header_encoding(&headers_with(HeaderName::from_static("x-note"), &[0xFF])),
        HeaderEncoding::Latin1
    );
}

#[test]
fn text_decode_value_keeps_utf8_text() {
    assert_eq!(
        decode_value("h\u{e9}llo".as_bytes(), HeaderEncoding::Utf8),
        "h\u{e9}llo"
    );
}

#[rstest]
#[case::ascii(HeaderEncoding::Ascii, &[0xe9], "\u{e9}")]
#[case::utf8(HeaderEncoding::Utf8, &[0xe9], "\u{e9}")]
#[case::latin1(HeaderEncoding::Latin1, &[0xc3, 0xa9], "\u{c3}\u{a9}")]
fn text_header_latin1(
    #[case] encoding: HeaderEncoding,
    #[case] bytes: &[u8],
    #[case] expected: &str,
) {
    assert_eq!(decode_value(bytes, encoding), expected);
}

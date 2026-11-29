fn decoded(content_type: Option<&str>, body: &ExchangeBody) -> UpstreamBodyText {
    let mut headers = HeaderMap::new();
    if let Some(value) = content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_str(value).unwrap());
    }
    decode_response_text(&headers, body)
}

fn headers_with(name: HeaderName, value: &[u8]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(name, HeaderValue::from_bytes(value).unwrap());
    headers
}

fn read_text(content_type: Option<&str>, bytes: &'static [u8]) -> String {
    match decoded(
        content_type,
        &ExchangeBody::Bytes(Bytes::from_static(bytes)),
    ) {
        UpstreamBodyText::Read(text) => text,
        UpstreamBodyText::NotRead => panic!("a buffered body is read"),
    }
}

#[test]
fn text_without_a_content_type_decodes_utf8() {
    assert_eq!(read_text(None, b"h\xc3\xa9llo"), "h\u{e9}llo");
}

#[test]
fn text_declared_charset_decodes_the_bytes() {
    assert_eq!(
        read_text(Some("text/plain; charset=windows-1252"), &[0x80]),
        "\u{20ac}"
    );
}

#[test]
fn text_quoted_and_uppercase_charset_is_read() {
    assert_eq!(
        read_text(Some(r#"text/plain; charset="UTF-8""#), b"h\xc3\xa9llo"),
        "h\u{e9}llo"
    );
    assert_eq!(
        read_text(Some(r#"text/plain; charset="windows-1252""#), &[0x80]),
        "\u{20ac}"
    );
}

#[test]
fn text_unknown_charset_falls_back_to_utf8() {
    assert_eq!(
        read_text(Some("text/plain; charset=x-no-such-codec"), b"h\xc3\xa9llo"),
        "h\u{e9}llo"
    );
}

#[test]
fn text_invalid_bytes_become_the_replacement_character() {
    assert_eq!(read_text(None, &[0xFF]), "\u{FFFD}");
}

#[test]
fn text_empty_body_is_the_empty_string() {
    assert_eq!(read_text(Some("text/plain; charset=utf-16"), &[]), "");
}

#[test]
fn text_unread_body_stays_unread() {
    assert_eq!(
        decoded(Some("text/plain"), &ExchangeBody::NotRead),
        UpstreamBodyText::NotRead
    );
}

#[test]
fn text_text_body_is_used_verbatim() {
    assert_eq!(
        decoded(
            Some("text/plain; charset=windows-1252"),
            &ExchangeBody::Text("WebSocket connection successful".to_owned())
        ),
        UpstreamBodyText::Read("WebSocket connection successful".to_owned())
    );
}

#[test]
fn text_latin1_label_uses_the_whatwg_windows_1252_codec() {
    assert_eq!(
        read_text(Some("text/plain; charset=iso-8859-1"), &[0x80]),
        "\u{20ac}"
    );
}

#[test]
fn text_utf16_label_reads_the_byte_order_mark() {
    assert_eq!(
        read_text(
            Some("text/plain; charset=utf-16"),
            &[0xFF, 0xFE, b'h', 0x00]
        ),
        "h"
    );
}

#[test]
fn text_utf16le_label_keeps_the_byte_order_mark() {
    assert_eq!(
        read_text(
            Some("text/plain; charset=utf-16le"),
            &[0xFF, 0xFE, b'h', 0x00]
        ),
        "\u{FEFF}h"
    );
}

#[test]
fn text_charset_after_a_quoted_parameter_is_read() {
    assert_eq!(
        read_text(
            Some(r#"multipart/form-data; boundary="a;b"; charset=utf-16"#),
            &[0xFF, 0xFE, b'h', 0x00]
        ),
        "h"
    );
}

#[test]
fn text_escaped_quote_stays_inside_a_quoted_parameter() {
    assert_eq!(
        read_text(
            Some(r#"text/plain; boundary="a\";b"; charset=windows-1252"#),
            &[0x80]
        ),
        "\u{20ac}"
    );
    assert_eq!(
        read_text(
            Some(r#"text/plain; boundary="a\""; charset=windows-1252"#),
            &[0x80]
        ),
        "\u{20ac}"
    );
}

#[test]
fn text_backslash_outside_quotes_is_a_plain_character() {
    assert_eq!(
        read_text(Some(r"text/plain\; charset=windows-1252"), &[0x80]),
        "\u{20ac}"
    );
}

#[test]
fn text_semicolon_inside_a_quoted_parameter_splits_nothing() {
    assert_eq!(
        read_text(
            Some(r#"text/plain; x="a; charset=windows-1252 ; y=z""#),
            &[0x80]
        ),
        "\u{FFFD}"
    );
}

#[test]
fn text_empty_charset_falls_back_to_utf8() {
    assert_eq!(
        read_text(Some("text/plain; charset="), b"h\xc3\xa9llo"),
        "h\u{e9}llo"
    );
}

#[test]
fn text_header_with_an_obs_text_byte_keeps_the_charset() {
    let mut bytes = b"text/plain; charset=windows-1252; x=".to_vec();
    bytes.push(0xFF);
    let headers = headers_with(CONTENT_TYPE, &bytes);
    assert_eq!(
        decode_response_text(&headers, &ExchangeBody::Bytes(Bytes::from_static(&[0x80]))),
        UpstreamBodyText::Read("\u{20ac}".to_owned())
    );
}

#[test]
fn text_header_with_utf8_text_keeps_the_charset() {
    let headers = headers_with(
        CONTENT_TYPE,
        "text/plain; charset=windows-1252; note=h\u{e9}llo".as_bytes(),
    );
    assert_eq!(
        decode_response_text(&headers, &ExchangeBody::Bytes(Bytes::from_static(&[0x80]))),
        UpstreamBodyText::Read("\u{20ac}".to_owned())
    );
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

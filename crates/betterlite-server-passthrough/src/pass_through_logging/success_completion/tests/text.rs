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

#[test]
fn text_unread_body_stays_unread() {
    assert_eq!(
        decoded(Some("text/plain"), &ExchangeBody::NotRead),
        UpstreamBodyText::NotRead
    );
}

#[test]
fn text_missing_bom_is_unreadable() {
    let body = ExchangeBody::Bytes(Bytes::from_static(b"A\0\0\0"));
    assert_eq!(
        decoded(Some("text/plain; charset=utf-32"), &body),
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

// betterlite-server reads the success handler's request headers through these helpers.
#[test]
fn text_shared_helpers_keep_the_httpx_text() {
    let ascii = headers_with(HeaderName::from_static("x-request-id"), b"req-123");
    assert_eq!(header_encoding(&ascii), HeaderEncoding::Ascii);
    let utf8 = headers_with(HeaderName::from_static("x-request-id"), b"req-\xc3\xa9");
    assert_eq!(header_encoding(&utf8), HeaderEncoding::Utf8);
    let latin1 = headers_with(HeaderName::from_static("x-request-id"), &[0xE9]);
    assert_eq!(header_encoding(&latin1), HeaderEncoding::Latin1);
    assert_eq!(
        decode_value(b"h\xc3\xa9llo", HeaderEncoding::Utf8),
        "h\u{e9}llo"
    );
    assert_eq!(decode_value(&[0xE9], HeaderEncoding::Latin1), "\u{e9}");
    assert_eq!(decode_value(&[0xE9], HeaderEncoding::Ascii), "\u{e9}");
    assert_eq!(decode_value(&[0xE9], HeaderEncoding::Utf8), "\u{e9}");
    assert_eq!(
        decode_value(&[0xC3, 0xA9], HeaderEncoding::Latin1),
        "\u{c3}\u{a9}"
    );
}

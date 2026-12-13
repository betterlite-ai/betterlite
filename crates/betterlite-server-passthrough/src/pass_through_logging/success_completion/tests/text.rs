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
fn text_text_body_is_used_verbatim() {
    assert_eq!(
        decoded(
            Some("text/plain; charset=windows-1252"),
            &ExchangeBody::Text("WebSocket connection successful".to_owned())
        ),
        UpstreamBodyText::Read("WebSocket connection successful".to_owned())
    );
}

// betterlite-server reads the success handler's request headers through these re-exported helpers.
#[test]
fn text_re_exported_helpers_keep_the_httpx_text() {
    let ascii = headers_with(HeaderName::from_static("x-request-id"), b"req-123");
    assert_eq!(header_encoding(&ascii), HeaderEncoding::Ascii);
    assert_eq!(decode_value(&[0xE9], HeaderEncoding::Latin1), "\u{e9}");
}

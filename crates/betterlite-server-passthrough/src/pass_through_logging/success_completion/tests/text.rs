fn decoded(content_type: Option<&str>, body: &ExchangeBody) -> UpstreamBodyText {
    let mut headers = HeaderMap::new();
    if let Some(value) = content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_str(value).unwrap());
    }
    decode_response_text(&headers, body)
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

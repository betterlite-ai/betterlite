#[test]
fn endpoint_authorization_header_is_sensitive() {
    let headers = provider::fields::http_headers(BTreeMap::from([(
        "authorization".to_owned(),
        secrecy::SecretString::from("secret"),
    )]))
    .unwrap();
    assert!(
        headers
            .get("authorization")
            .is_some_and(http::HeaderValue::is_sensitive)
    );
}

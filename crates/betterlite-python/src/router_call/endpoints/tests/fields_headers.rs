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

#[rstest]
#[case::count_limit(256, 1, None)]
#[case::count_exceeded(257, 1, Some("256 header fields"))]
#[case::byte_limit(1, 65_533, None)]
#[case::byte_exceeded(1, 65_534, Some("64 KiB"))]
fn endpoint_header_limits(
    #[case] count: usize,
    #[case] length: usize,
    #[case] rejected: Option<&str>,
) {
    let mut args = arguments(r#"{"name":"docs","mock_response":{"id":"vs_mock"}}"#);
    let headers = (0..count)
        .map(|index| (format!("x{index:02}"), Json::Text("x".repeat(length))))
        .collect();
    args.insert("extra_headers".to_owned(), Json::Object(headers));
    let outcome = dispatch("avector_store_create", args);
    if let Some(message) = rejected {
        assert!(outcome.err().unwrap().to_string().contains(message));
    } else {
        let GenericOutcome::Json(Json::Object(fields)) = outcome.unwrap() else {
            panic!("expected a mock vector store")
        };
        assert_eq!(fields.get("id"), Some(&Json::Text("vs_mock".to_owned())));
    }
}

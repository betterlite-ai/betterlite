#[test]
fn endpoint_authorization_header_is_sensitive() {
    let headers = provider::fields::http_headers(BTreeMap::from([(
        "authorization".to_owned(),
        SecretString::from("secret"),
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
#[case::byte_limit(1, 0xFFFD, None)]
#[case::byte_exceeded(1, 0xFFFE, Some("64 KiB"))]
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

#[rstest]
#[case::create_count("acreate_batch", 0x80E8, 1, "256 header fields")]
#[case::retrieve_count("aretrieve_batch", 0x80E8, 1, "256 header fields")]
#[case::cancel_count("acancel_batch", 0x80E8, 1, "256 header fields")]
#[case::upload_count("acreate_file", 0x80E8, 1, "256 header fields")]
#[case::upload_bytes("acreate_file", 1, 0xFFFE, "64 KiB")]
#[case::create_bytes("acreate_batch", 1, 0xFFFF, "64 KiB")]
#[case::retrieve_bytes("aretrieve_batch", 1, 0xFFFF, "64 KiB")]
fn endpoint_batch_header_limits(
    #[case] name: &str,
    #[case] count: usize,
    #[case] length: usize,
    #[case] expected: &str,
) {
    let mut args = arguments(
        r#"{"model":"openai/gpt-4o","api_key":"sk-test","api_base":"http://127.0.0.1:1","batch_id":"batch-1","input_file_id":"file-1","endpoint":"/v1/chat/completions","completion_window":"24h"}"#,
    );
    if name == "acreate_file" {
        args.extend(arguments(r#"{"file":"YQ==","purpose":"assistants"}"#));
    }
    let headers = (0..count)
        .map(|index| (format!("x{index:02}"), Json::Text("x".repeat(length))))
        .collect();
    args.insert("extra_headers".to_owned(), Json::Object(headers));
    let error = failure(name, args);
    let GenericError::Failed(details) = error else {
        panic!("expected an argument failure");
    };
    assert!(matches!(
        details.cause,
        FailureCause::Argument { key, expected: limit }
        if key == "extra_headers" && limit.contains(expected)
    ));
}

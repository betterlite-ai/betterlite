#[rstest]
#[case::embedding(
    "embedding",
    r#"{"model":"openai/small","input":"hi"}"#,
    "400 Bad Request",
    "BadRequestError",
    400
)]
#[case::limited(
    "aembedding",
    r#"{"model":"openai/small","input":"hi"}"#,
    "429 Too Many Requests",
    "RateLimitError",
    429
)]
#[case::vector(
    "avector_store_search",
    r#"{"vector_store_id":"vs-1","query":"trees"}"#,
    "400 Bad Request",
    "BadRequestError",
    400
)]
#[case::vector_limited(
    "avector_store_search",
    r#"{"vector_store_id":"vs-1","query":"trees"}"#,
    "429 Too Many Requests",
    "RateLimitError",
    429
)]
#[case::vector_invalid(
    "avector_store_search",
    r#"{"vector_store_id":"vs-1","query":"trees"}"#,
    "429 Too Many Requests",
    "BadRequestError",
    429
)]
#[case::edit(
    "aimage_edit",
    r#"{"model":"openai/dall-e-2","image":"YQ==","prompt":"cat"}"#,
    "400 Bad Request",
    "BadRequestError",
    400
)]
#[case::video_generation(
    "avideo_generation",
    r#"{"model":"openai/sora-2","prompt":"cat"}"#,
    "400 Bad Request",
    "BadRequestError",
    400
)]
fn endpoint_provider_failure(
    #[case] name: &str,
    #[case] request: &str,
    #[case] status: &str,
    #[case] kind: &str,
    #[case] code: u16,
) {
    let body = if kind == "RateLimitError" && name == "avector_store_search" {
        r#"{"error":{"message":"rate limit exceeded","type":"rate_limit_error","code":"denied","param":"input"}}"#
    } else {
        r#"{"error":{"message":"invalid input","type":"invalid_request_error","code":"denied","param":"input"}}"#
    };
    let server = serve(
        reply(
            status,
            &[
                ("content-type", "application/json"),
                ("x-vendor", "vendor"),
                ("x-vendor", "second"),
            ],
            body,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let mut args = arguments(request);
    args.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let error = failure(name, args);
    let payload = super::NativeErrorPayload::from_endpoint_error(&error, false);
    assert_eq!(payload.kind, kind);
    assert_eq!(payload.status_code, Some(code));
    assert!(payload.headers.is_empty());
    assert!(payload.sdk_body.is_none());
    if name == "avector_store_search" {
        let GenericError::Failed(details) = &error else {
            panic!("expected a provider failure");
        };
        assert!(details.response_headers.is_none());
    }
    if kind == "RateLimitError" {
        let Some(Json::Object(fields)) = payload.body else {
            panic!("expected rate limit fields")
        };
        assert_eq!(
            fields.get("type"),
            Some(&Json::Text("throttling_error".to_owned()))
        );
        assert_eq!(fields.get("code"), Some(&Json::Text("429".to_owned())));
        assert!(!fields.contains_key("param"));
    } else {
        assert_eq!(payload.body, None);
    }
    server.finish().unwrap();
}

#[test]
fn endpoint_image_bad_request_type() {
    let response =
        r#"{"error":{"message":"rejected","type":"bad_input","param":"input","code":"denied"}}"#;
    let (result, line, _body) = resource(
        "image_generation",
        r#"{"model":"openai/dall-e-3","prompt":"cat"}"#,
        response,
        "400 Bad Request",
    );
    assert!(line.starts_with("POST /v1/images/generations "));
    let Err(error) = result else {
        panic!("expected an image provider rejection");
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.status_code, Some(400));
    let Some(Json::Object(fields)) = payload.body else {
        panic!("missing image provider fields");
    };
    assert_eq!(
        fields.get("type"),
        Some(&Json::Text("bad_input".to_owned()))
    );
}

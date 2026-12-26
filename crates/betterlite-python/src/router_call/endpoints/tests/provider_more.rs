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
            .is_some_and(|value| value.is_sensitive())
    );
}
#[test]
fn endpoint_embedding_plain_dispatch_hidden_params() {
    let args = arguments(
        r#"{"model":"openai/text-embedding-3-small","input":"hi","model_info":{"id":"east"}}"#,
    );
    let (result, line, _head, body) = call_server("embedding", args, EMBEDDING);
    assert!(line.starts_with("POST /v1/embeddings "), "{line}");
    assert!(body.contains("hi"), "{body}");
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected an embedding object")
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("expected hidden params")
    };
    assert_eq!(hidden.len(), 3_usize);
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
}
#[test]
fn endpoint_embedding_resource_failure() {
    let args = r#"{"model":"openai/small","input":"hi","extra_headers":{"x-test":"a"}}"#;
    let (result, line, body) = resource(
        "aembedding",
        args,
        r#"{"error":{"message":"denied","type":"authentication_error","code":"invalid_api_key"}}"#,
        "401 Unauthorized",
    );
    assert!(line.starts_with("POST /v1/embeddings "), "{line}");
    assert!(body.contains("hi"), "{body}");
    let Err(error) = result else {
        panic!("expected an embedding failure")
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.status_code, Some(401));
}
#[test]
fn endpoint_embedding_resource_hidden_params() {
    let args = arguments(
        r#"{"model":"openai/text-embedding-3-small","input":"hi","extra_headers":{"x-test":"a"}}"#,
    );
    let (result, line, head, body) = call_server("aembedding", args, EMBEDDING);
    assert!(line.starts_with("POST /v1/embeddings "), "{line}");
    assert!(head.contains("x-test: a"), "{head}");
    assert!(body.contains("hi"), "{body}");
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected an embedding object")
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("expected hidden params")
    };
    assert_eq!(hidden.len(), 4_usize);
    assert_eq!(
        hidden.get("custom_llm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
}
#[test]
fn endpoint_video_custom_provider_model_handling() {
    let cases = [
        ("openai/sora-2", "sora-2"),
        ("anthropic/claude-video", "anthropic/claude-video"),
        ("custom-video-model", "custom-video-model"),
    ];
    for (model, expected) in cases {
        let text =
            format!(r#"{{"model":"{model}","prompt":"cat","custom_llm_provider":"openai"}}"#);
        let (result, line, _head, body) = call_server(
            "avideo_generation",
            arguments(&text),
            r#"{"id":"vid-1","object":"video","status":"queued"}"#,
        );
        assert!(line.starts_with("POST /v1/videos "), "{line}");
        assert!(body.contains(expected), "{body}");
        let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
            panic!("expected a video object")
        };
        let Some(Json::Text(id)) = fields.get("id") else {
            panic!("expected wrapped id")
        };
        let decoded = decode_video_id_with_provider(id);
        assert_eq!(decoded.video_id, "vid-1");
        assert_eq!(decoded.custom_llm_provider.as_deref(), Some("openai"));
        assert_eq!(decoded.model_id.as_deref(), Some(expected));
    }
}
#[test]
fn endpoint_video_empty_provider_id_default() {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"id":"vid-1","object":"video","status":"completed"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let mut args = arguments(
        r#"{"video_id":"video_bGl0ZWxsbTpjdXN0b21fbGxtX3Byb3ZpZGVyOjttb2RlbF9pZDo7dmlkZW9faWQ6dmlkLTE="}"#,
    );
    args.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let GenericOutcome::Json(Json::Object(fields)) = dispatch("avideo_status", args).unwrap()
    else {
        panic!("expected a video object")
    };
    let request = server.finish().unwrap();
    assert!(
        request.line.starts_with("GET /v1/videos/vid-1 "),
        "{}",
        request.line
    );
    let Some(Json::Text(id)) = fields.get("id") else {
        panic!("expected wrapped id")
    };
    let decoded = decode_video_id_with_provider(id);
    assert_eq!(decoded.video_id, "vid-1");
    assert_eq!(decoded.custom_llm_provider.as_deref(), Some("openai"));
}

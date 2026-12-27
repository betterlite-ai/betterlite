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

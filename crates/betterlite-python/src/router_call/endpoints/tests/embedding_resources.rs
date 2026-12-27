use betterlite_http_fixture::server::serve_each;

#[test]
fn endpoint_model_free_moderation() {
    let (result, line, _head, body) =
        call_server("moderation", arguments(r#"{"input":"hi"}"#), MODERATION);
    assert!(line.starts_with("POST /v1/moderations "));
    assert_eq!(arguments(&body), arguments(r#"{"input":"hi"}"#));
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected a moderation response");
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("missing moderation metadata");
    };
    assert_eq!(hidden.get("litellm_model_name"), Some(&Json::Null));
}

#[test]
fn endpoint_embedding_plain_dispatch_hidden_params() {
    let args = arguments(
        r#"{"model":"openai/small","input":"hi","model_info":{"id":"east"},"dimensions":2,"allowed_openai_params":["dimensions"],"extra_query":{"foo":"bar"}}"#,
    );
    let (result, line, _head, body) = call_server("aembedding", args, EMBEDDING);
    assert!(line.starts_with("POST /v1/embeddings "), "{line}");
    assert!(body.contains("hi"), "{body}");
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected an embedding object")
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("expected hidden params")
    };
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
    assert_eq!(
        hidden.get("custom_llm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
    let data = arguments(&body);
    assert_eq!(
        data.get("dimensions"),
        Some(&serde_json::from_str::<Json>("2").unwrap())
    );
    assert_eq!(
        data.get("extra_query"),
        Some(&Json::Object(arguments(r#"{"foo":"bar"}"#)))
    );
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
#[rstest]
#[case::default(
    "aembedding",
    r#"{"model":"openai/text-embedding-3-small","input":"hi","mock_response":[0.2]}"#,
    "https://api.openai.com"
)]
#[case::alias("aembedding", r#"{"model":"openai/text-embedding-3-small","input":"hi","mock_response":[0.2],"base_url":"https://embedding.example/v1"}"#, "https://embedding.example/v1")]
#[case::gemini(
    "embedding",
    r#"{"model":"gemini/gemini-embedding-001","input":"hi","mock_response":[0.2]}"#,
    "https://generativelanguage.googleapis.com/v1beta/models/gemini-embedding-001:generateContent"
)]
fn endpoint_embedding_mock_base(#[case] name: &str, #[case] args: &str, #[case] expected: &str) {
    let GenericOutcome::Json(Json::Object(fields)) = dispatch(name, arguments(args)).unwrap()
    else {
        panic!("expected an embedding object");
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("expected hidden params");
    };
    assert_eq!(
        hidden.get("api_base"),
        Some(&Json::Text(expected.to_owned()))
    );
    assert!(
        matches!(hidden.get("litellm_model_name"), Some(Json::Text(model)) if !model.is_empty())
    );
    assert!(matches!(hidden.get("litellm_call_id"), Some(Json::Text(id)) if !id.is_empty()));
    if name == "aembedding" {
        assert_eq!(
            hidden.get("custom_llm_provider"),
            Some(&Json::Text("openai".to_owned()))
        );
        assert_eq!(
            hidden.get("response_cost").cloned().unwrap(),
            serde_json::from_str::<Json>("2e-7").unwrap()
        );
    }
}
#[test]
fn endpoint_embedding_resource_hidden_params() {
    let args = arguments(
        r#"{"model":"openai/small","input":"hi","extra_headers":{"x-test":"a"},"dimensions":2,"allowed_openai_params":["dimensions"]}"#,
    );
    let (result, line, head, body) = call_server("aembedding", args, EMBEDDING);
    assert!(line.starts_with("POST /v1/embeddings "), "{line}");
    assert!(head.contains("x-test: a"), "{head}");
    assert!(body.contains("hi"), "{body}");
    assert_eq!(
        arguments(&body).get("dimensions"),
        Some(&serde_json::from_str::<Json>("2").unwrap())
    );
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected an embedding object")
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("expected hidden params")
    };
    assert_eq!(
        hidden.get("custom_llm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
}

#[test]
fn endpoint_model_free_error() {
    let (result, line, body) = resource(
        "moderation",
        r#"{"input":"hi"}"#,
        r#"{"error":{"message":"rejected","type":"bad_input","param":"input"}}"#,
        "400 Bad Request",
    );
    assert!(line.starts_with("POST /v1/moderations "));
    assert_eq!(arguments(&body), arguments(r#"{"input":"hi"}"#));
    let Err(error) = result else {
        panic!("expected a rejection")
    };
    let payload = super::NativeErrorPayload::from_sdk_error(&error);
    assert_eq!(payload.status_code, Some(400));
    assert_eq!(payload.sdk_body.unwrap().param.as_deref(), Some("input"));
}

#[test]
fn endpoint_model_free_retry() {
    let headers = [("content-type", "application/json")];
    let server = serve_each(vec![
        reply("429 Too Many Requests", &headers, "{}"),
        reply("500 Internal Server Error", &headers, "{}"),
        reply("200 OK", &headers, MODERATION),
    ])
    .unwrap();
    let mut args = arguments(r#"{"api_key":"sk-test","input":"hi"}"#);
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let answer = dispatch("moderation", args).unwrap();
    assert!(matches!(answer, GenericOutcome::Json(Json::Object(_))));
    let requests = server.finish().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests {
        assert_eq!(arguments(&request.body), arguments(r#"{"input":"hi"}"#));
    }
}

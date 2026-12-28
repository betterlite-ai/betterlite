use crate::embeddings::{convert::EmbeddingArguments, request::build as embedding_request};
use betterlite_http_fixture::server::serve_each;

fn model_free_call(replies: Vec<Vec<u8>>) -> (Result<GenericOutcome, GenericError>, usize) {
    let server = serve_each(replies).unwrap();
    let env = BTreeMap::from([
        (
            "OPENAI_BASE_URL".to_owned(),
            format!("http://{}/v1", server.address),
        ),
        ("OPENAI_API_KEY".to_owned(), "sk-test".to_owned()),
    ]);
    let client = outbound_client(&env).unwrap();
    let tools = NativeToolCalls::new().unwrap();
    let mut ports =
        provider::entries(&client, Arc::new(SystemClock::new()), env, tools.cache).unwrap();
    super::destination::guard(&mut ports.entries, [], &FallbackSettings::default());
    let executors = GenericExecutors::new(ports.entries).unwrap();
    let executor = executors.executor("moderation").unwrap();
    let request = GenericRequest {
        call_type: "moderation".to_owned(),
        args: arguments(r#"{"input":"hi"}"#),
        logging: None,
        caller: None,
    };
    let answer = get_runtime().block_on(executor.call(request));
    let requests = server.finish().unwrap();
    for sent in &requests {
        assert!(sent.line.starts_with("POST /v1/moderations "));
        assert!(sent.head.contains("Bearer sk-test"));
        assert_eq!(arguments(&sent.body), arguments(r#"{"input":"hi"}"#));
    }
    (answer, requests.len())
}

#[test]
fn endpoint_model_free_moderation() {
    let headers = [("content-type", "application/json")];
    let (result, attempts) = model_free_call(vec![reply("200 OK", &headers, MODERATION)]);
    assert_eq!(attempts, 1);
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
#[case::blocking(
    "embedding",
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
    let mut request = arguments(args);
    let model = request.get("model").cloned().unwrap();
    request.insert(
        "model_info".to_owned(),
        Json::Object(arguments(r#"{"id":"east"}"#)),
    );
    let GenericOutcome::Json(Json::Object(fields)) = dispatch(name, request).unwrap() else {
        panic!("expected an embedding object");
    };
    let data: Json =
        serde_json::from_str(r#"[{"object":"embedding","index":0,"embedding":[0.2]}]"#).unwrap();
    assert_eq!(fields.get("data"), Some(&data));
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("expected hidden params");
    };
    assert_eq!(
        hidden.get("api_base"),
        Some(&Json::Text(expected.to_owned()))
    );
    assert_eq!(hidden.get("litellm_model_name"), Some(&model));
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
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
#[rstest]
#[case::dimensions(r#"{"dimensions":8,"encoding_format":"float"}"#, Some(8))]
#[case::dropped(r#"{"dimensions":8,"additional_drop_params":["dimensions"]}"#, None)]
#[case::dropped_encoding(r#"{"encoding_format":"base64","drop_params":true}"#, None)]
fn endpoint_vertex_embed_params(
    #[case] args: &str,
    #[case] dimensions: Option<u32>,
    #[values("gemini", "vertex_ai")] provider: &str,
) {
    let arguments: EmbeddingArguments = serde_json::from_str(args).unwrap();
    let request = embedding_request(
        &arguments,
        "gemini-embedding-001",
        provider,
        false,
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(request.dimensions, dimensions);
    assert_eq!(request.encoding_format, None);
}
#[rstest]
#[case::user(
    r#"{"model":"gemini/gemini-embedding-001","input":"hi","mock_response":[0.2],"user":"caller"}"#,
    "user"
)]
#[case::base64(r#"{"model":"gemini/gemini-embedding-001","input":"hi","mock_response":[0.2],"encoding_format":"base64"}"#, "encoding_format")]
fn endpoint_gemini_bad_params(#[case] args: &str, #[case] field: &str) {
    let error = failure("embedding", arguments(args));
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "UnsupportedParamsError");
    assert!(payload.message.contains(field), "{}", payload.message);
}

const GEMINI_REPLY: &str = r#"{"embeddings":[{"values":[0.1,0.2]}]}"#;

#[rstest]
#[case::count("headers", 257, 1, "256 header fields")]
#[case::bytes("extra_headers", 1, 0xFFFF, "64 KiB")]
fn endpoint_gemini_headers(
    #[case] key: &str,
    #[case] count: usize,
    #[case] length: usize,
    #[case] limit: &str,
) {
    let mut args = arguments(r#"{"model":"gemini/gemini-embedding-001","input":"hi"}"#);
    let nested = (0..count)
        .map(|index| (format!("x-nested-{index}"), Json::Text("x".repeat(length))))
        .collect();
    let body = RequestMap::from([(key.to_owned(), Json::Object(nested))]);
    let mut invalid = args.clone();
    invalid.extend(body.clone());
    assert!(failure("aembedding", invalid).to_string().contains(limit));

    args.insert("extra_body".to_owned(), Json::Object(body));
    let (result, line, head, sent) = call_server("aembedding", args, GEMINI_REPLY);
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
    assert!(line.contains(":batchEmbedContents"));
    assert!(!head.contains("x-nested-"));
    assert!(!sent.contains("x-nested-"));
}

#[test]
fn endpoint_gemini_header_merge() {
    let args = arguments(
        r#"{"model":"gemini/gemini-embedding-001","input":"hi","headers":{"x-kept":"yes","x-scope":"base"},"extra_headers":{"x-scope":"extra"},"extra_body":{"extra_headers":{"x-kept":"nested"}}}"#,
    );
    let (result, _line, head, _body) = call_server("embedding", args, GEMINI_REPLY);
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
    assert!(head.contains("x-kept: yes"));
    assert!(head.contains("x-scope: extra"));
    assert!(!head.contains("x-kept: nested"));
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
    let body = r#"{"error":{"message":"rejected","type":"bad_input","param":"input"}}"#;
    let (result, attempts) = model_free_call(vec![reply(
        "400 Bad Request",
        &[("content-type", "application/json")],
        body,
    )]);
    assert_eq!(attempts, 1);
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
    let (answer, attempts) = model_free_call(vec![
        reply("429 Too Many Requests", &headers, "{}"),
        reply("500 Internal Server Error", &headers, "{}"),
        reply("200 OK", &headers, MODERATION),
    ]);
    assert_eq!(attempts, 3);
    assert!(matches!(
        answer.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
}

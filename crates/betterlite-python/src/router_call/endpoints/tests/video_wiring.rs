#[rstest]
#[case::openai_prefix("openai/sora-2", "sora-2")]
#[case::anthropic_prefix("anthropic/claude-video", "anthropic/claude-video")]
#[case::unprefixed("custom-video-model", "custom-video-model")]
fn endpoint_video_custom_provider_model_handling(#[case] model: &str, #[case] expected: &str) {
    let text = format!(r#"{{"model":"{model}","prompt":"cat","custom_llm_provider":"openai"}}"#);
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

#[rstest]
#[case::page(r#"{"data":[],"has_more":false}"#, "200 OK")]
#[case::provider(r#"{"data":[],"_hidden_params":{"origin":"provider"}}"#, "200 OK")]
#[case::error(r#"{"error":{"message":"denied"}}"#, "400 Bad Request")]
fn endpoint_blocking_video_list(#[case] body: &str, #[case] status: &str) {
    let (result, line, _) = resource(
        "video_list",
        r#"{"model":"openai/sora-2","model_info":{"id":"east"},"litellm_metadata":{"model_group":"public"}}"#,
        body,
        status,
    );
    assert!(line.starts_with("GET /v1/videos "));
    let GenericOutcome::Json(Json::Object(page)) = result.unwrap() else {
        panic!("expected a video list response");
    };
    assert_eq!(page, arguments(body));
}

#[rstest]
#[case::page(r#"{"data":[]}"#, "200 OK")]
#[case::error(r#"{"error":{"message":"denied"}}"#, "400 Bad Request")]
fn endpoint_video_list_route(#[case] body: &str, #[case] status: &str) {
    Python::initialize();
    let server = serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let settings = format!(
        r#"{{"num_retries":0,"model_list":[{{"model_name":"public","model_info":{{"id":"east"}},"litellm_params":{{"model":"openai/sora-2","api_base":"http://{}/v1","api_key":"sk-test"}}}}]}}"#,
        server.address
    );
    let (built, caches) = assemble_endpoints(&settings);
    let router = from_assembled(built, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let args = arguments(r#"{"model":"public"}"#);
    let result = get_runtime().block_on(endpoints.0.factory.call("avideo_list", args));
    assert!(server.finish().unwrap().line.starts_with("GET /v1/videos "));
    let GenericOutcome::Json(Json::Object(page)) = result.unwrap() else {
        panic!("expected a video list response");
    };
    let Some(Json::Object(hidden)) = page.get("_hidden_params") else {
        panic!("missing route")
    };
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
    let Some(Json::Object(headers)) = hidden.get("additional_headers") else {
        panic!("missing headers")
    };
    assert_eq!(
        headers.get("x-litellm-model-group"),
        Some(&Json::Text("public".to_owned()))
    );
    assert_eq!(page.contains_key("data"), status == "200 OK");
}

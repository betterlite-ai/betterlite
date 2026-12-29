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
#[case::page(
    r#"{"data":[]}"#,
    r#"{"model_id":"east","additional_headers":{"x-litellm-model-group":"public"}}"#
)]
#[case::provider(
    r#"{"data":[],"_hidden_params":{"origin":"provider","model_id":"upstream","additional_headers":{"x-trace":"abc","x-litellm-model-group":"stale"}}}"#,
    r#"{"origin":"provider","model_id":"upstream","additional_headers":{"x-trace":"abc","x-litellm-model-group":"public"}}"#
)]
#[case::empty_id(
    r#"{"data":[],"_hidden_params":{"model_id":"","additional_headers":null}}"#,
    r#"{"model_id":"east","additional_headers":{"x-litellm-model-group":"public"}}"#
)]
fn endpoint_async_page_adapter(#[case] body: &str, #[case] expected: &str) {
    let (result, _, _) = resource(
        "avideo_list",
        r#"{"model":"openai/sora-2","model_info":{"id":"east"},"litellm_metadata":{"model_group":"public"}}"#,
        body,
        "200 OK",
    );
    let GenericOutcome::Json(page) = result.unwrap() else {
        panic!("expected an async page");
    };
    assert_eq!(
        object_field(&page, "_hidden_params"),
        Some(&Json::Object(arguments(expected)))
    );
}

#[rstest]
#[case::page(r#"{"data":[]}"#, "200 OK", "public", false)]
#[case::error(
    r#"{"error":{"message":"denied"}}"#,
    "400 Bad Request",
    "public",
    false
)]
#[case::deployment_id(r#"{"data":[]}"#, "200 OK", "east", false)]
#[case::specific(r#"{"data":[]}"#, "200 OK", "openai/sora-2", true)]
fn endpoint_video_list_route(
    #[case] body: &str,
    #[case] status: &str,
    #[case] model: &str,
    #[case] specific: bool,
) {
    Python::initialize();
    let response = reply(status, &[("content-type", "application/json")], body);
    let server = serve(response, Duration::ZERO).unwrap();
    let limits = if model == "public" {
        ""
    } else {
        r#""rpm":7,"tpm":100,"#
    };
    let settings = format!(
        r#"{{"num_retries":0,"model_list":[{{"model_name":"public","model_info":{{"id":"east"}},"litellm_params":{{{limits}"model":"openai/sora-2","api_base":"http://{}/v1","api_key":"sk-test"}}}}]}}"#,
        server.address
    );
    let (built, caches) = assemble_endpoints(&settings);
    let router = from_assembled(built, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let args = arguments(&format!(
        r#"{{"model":"{model}","specific_deployment":{specific}}}"#
    ));
    let result = get_runtime().block_on(endpoints.0.factory.call("avideo_list", args));
    let GenericOutcome::Json(Json::Object(page)) = result.unwrap() else {
        panic!("expected a video list response");
    };
    assert!(server.finish().unwrap().line.starts_with("GET /v1/videos "));
    let Some(Json::Object(hidden)) = page.get("_hidden_params") else {
        panic!("missing route")
    };
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
    let Some(Json::Object(headers)) = hidden.get("additional_headers") else {
        panic!("missing headers")
    };
    assert_eq!(
        headers.get("x-litellm-model-group"),
        Some(&Json::Text(model.to_owned()))
    );
    assert!(!headers.keys().any(|key| key.starts_with("x-ratelimit-")));
    assert_eq!(page.contains_key("data"), status == "200 OK");
}

#[rstest]
#[case::page("200 OK", r#"{"data":[]}"#, 135, Some("litellm_metadata"))]
#[case::error(
    "400 Bad Request",
    r#"{"error":{"message":"denied"}}"#,
    135,
    Some("metadata")
)]
#[case::provider(
    "200 OK",
    r#"{"data":[],"_hidden_params":{"additional_headers":{"x-ratelimit-remaining-tokens":9}}}"#,
    9,
    None
)]
fn endpoint_video_list_usage(
    #[case] status: &str,
    #[case] body: &str,
    #[case] remaining: i64,
    #[case] channel: Option<&str>,
) {
    Python::initialize();
    let server = serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let router = video_usage_router(server.address);
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let mut args = arguments(r#"{"model":"public"}"#);
    if let Some(key) = channel {
        let marker = arguments(r#"{"_litellm_router_usage_counted_tokens":0}"#);
        args.insert(key.to_owned(), Json::Object(marker));
    }
    let result = get_runtime().block_on(endpoints.0.factory.call("avideo_list", args));
    let GenericOutcome::Json(page) = result.unwrap() else {
        panic!("expected a video list response");
    };
    let line = server.finish().unwrap().line;
    assert!(line.starts_with("GET /v1/videos "), "{line}");
    let expected = arguments(body);
    assert_eq!(object_field(&page, "data"), expected.get("data"));
    assert_eq!(object_field(&page, "error"), expected.get("error"));
    let hidden = object_field(&page, "_hidden_params").unwrap();
    let text = |name: &str| Json::Text(name.to_owned());
    assert_eq!(object_field(hidden, "model_id"), Some(&text("east")));
    let headers = object_field(hidden, "additional_headers").unwrap();
    let value = |key| object_field(headers, key).unwrap();
    let number = |count: i64| Json::Number(Number::from(count));
    assert_eq!(value("x-litellm-model-group"), &text("public"));
    assert_eq!(value("x-ratelimit-limit-requests"), &number(10));
    assert_eq!(value("x-ratelimit-remaining-requests"), &number(8));
    assert_eq!(value("x-ratelimit-limit-tokens"), &number(150));
    assert_eq!(value("x-ratelimit-remaining-tokens"), &number(remaining));
    assert_eq!(value("x-litellm-attempted-retries"), &number(0));
    assert_eq!(value("x-litellm-attempted-fallbacks"), &number(0));
}

fn video_usage_router(address: SocketAddr) -> NativeRouter {
    // The provider reads litellm_params.order as the video sort direction.
    let settings = format!(
        r#"{{"num_retries":0,"default_litellm_params":{{"metadata":{{"model_group":"misc","_litellm_router_usage_counted_tokens":0}}}},"model_list":[
        {{"model_name":"public","model_info":{{"id":"east","order":1}},"litellm_params":{{"model":"openai/sora-2","rpm":7,"tpm":100,"api_base":"http://{address}/v1","api_key":"sk-test"}}}},
        {{"model_name":"public","model_info":{{"id":"west","order":2}},"litellm_params":{{"model":"openai/sora-2-pro","rpm":3,"tpm":50,"api_base":"http://{address}/v1","api_key":"sk-test"}}}},
        {{"model_name":"other","model_info":{{"id":"other"}},"litellm_params":{{"model":"openai/sora-2","rpm":9,"tpm":900}}}}
    ]}}"#
    );
    let (built, caches) = assemble_endpoints(&settings);
    let keys = usage_keys("west", "openai/sora-2-pro", EndpointClock.now().to_utc());
    caches.counters.write(&keys.tpm, 15, None);
    caches.counters.write(&keys.rpm, 1, None);
    from_assembled(built, caches).unwrap()
}

#[test]
fn endpoint_video_initial_trace() {
    Python::initialize();
    let port = RefusedPort::bind().unwrap();
    let router = video_usage_router(port.address);
    let mut args = arguments(r#"{"model":"public","original_generic_function":"avideo_list"}"#);
    router
        .endpoints
        .parts
        .fallbacks
        .update("public", &mut args, "litellm_metadata")
        .unwrap();
    let Some(Json::Object(fields)) = args.get("litellm_metadata") else {
        panic!("missing fallback metadata");
    };
    assert_eq!(
        fields.get("model_group"),
        Some(&Json::Text("public".to_owned()))
    );
    assert!(matches!(args.get("litellm_trace_id"), Some(Json::Text(id)) if !id.is_empty()));
}

#[test]
fn endpoint_video_list_fallback() {
    Python::initialize();
    // A JSON error dictionary is a valid video page, so force a decoding failure.
    let primary = serve(reply("500 Server Error", &[], "{"), Duration::ZERO).unwrap();
    let backup = serve(reply("200 OK", &[], r#"{"data":[]}"#), Duration::ZERO).unwrap();
    let settings = format!(
        r#"{{"num_retries":0,"fallbacks":[{{"public":["backup"]}}],
        "default_litellm_params":{{"metadata":{{"model_group":"misc","_litellm_router_usage_counted_tokens":0}}}},"model_list":[
        {{"model_name":"public","model_info":{{"id":"east"}},"litellm_params":{{"model":"openai/sora-2","rpm":7,"tpm":100,"api_base":"http://{}/v1","api_key":"sk-first"}}}},
        {{"model_name":"backup","model_info":{{"id":"west"}},"litellm_params":{{"model":"openai/sora-2-pro","rpm":12,"tpm":200,"api_base":"http://{}/v1","api_key":"sk-second"}}}}
    ]}}"#,
        primary.address, backup.address
    );
    let (built, caches) = assemble_endpoints(&settings);
    let keys = usage_keys("west", "openai/sora-2-pro", EndpointClock.now().to_utc());
    caches.counters.write(&keys.rpm, 2, None);
    caches.counters.write(&keys.tpm, 17, None);
    let router = from_assembled(built, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let args = arguments(r#"{"model":"public"}"#);
    let result = get_runtime().block_on(endpoints.0.factory.call("avideo_list", args));
    let GenericOutcome::Json(page) = result.unwrap() else {
        panic!("expected a fallback video page");
    };
    let first = primary.finish().unwrap();
    assert!(first.line.starts_with("GET /v1/videos "));
    assert!(backup.finish().unwrap().line.starts_with("GET /v1/videos "));
    let hidden = object_field(&page, "_hidden_params").unwrap();
    let text = |name: &str| Json::Text(name.to_owned());
    assert_eq!(object_field(hidden, "model_id"), Some(&text("west")));
    let headers = object_field(hidden, "additional_headers").unwrap();
    let value = |key| object_field(headers, key).unwrap();
    let number = |count: i64| Json::Number(Number::from(count));
    assert_eq!(value("x-litellm-model-group"), &text("backup"));
    assert_eq!(value("x-ratelimit-limit-requests"), &number(12));
    assert_eq!(value("x-ratelimit-remaining-requests"), &number(9));
    assert_eq!(value("x-ratelimit-limit-tokens"), &number(200));
    assert_eq!(value("x-ratelimit-remaining-tokens"), &number(183));
    assert_eq!(value("x-litellm-attempted-fallbacks"), &number(1));
}

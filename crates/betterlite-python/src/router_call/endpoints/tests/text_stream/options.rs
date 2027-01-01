#[test]
fn endpoint_text_stream_chat_args() {
    use super::provider::text_stream::prepare_chat;

    let mut args = arguments(
        r#"{"model":"provider-name","messages":[],"complete_response":true,"stream":true}"#,
    );
    let expected = arguments(
        r#"{"model":"public","messages":[{"role":"user","content":"cat"}],"stream":true}"#,
    );
    let messages = expected.get("messages").unwrap().clone();
    prepare_chat(&mut args, "public".to_owned(), messages);
    assert_eq!(args, expected);
}

#[tokio::test]
async fn endpoint_text_stream_details() {
    let details = r#""total_tokens":12,"prompt_tokens_details":{"cached_tokens":2},"completion_tokens_details":{"reasoning_tokens":4}"#;
    let usage = TEXT_USAGE.replace(r#""total_tokens":12"#, details);
    let body = text_stream_body(&format!("{usage}{TEXT_ZERO_USAGE}"), true);
    let (router, result) = routed_text_stream(complete_sse(&body)).await;
    let fields = result.unwrap();
    assert_text_reply(&fields, TextReply::Chunks(Some(12)), 12);
    let chunks = text_chunks(&fields);
    let report = chunks.last().unwrap().usage.as_ref().unwrap();
    let prompt = report.prompt_tokens_details.as_ref().unwrap();
    let completion = report.completion_tokens_details.as_ref().unwrap();
    assert_eq!(prompt.cached_tokens, Some(2));
    let reasoning = completion.extra.get("reasoning_tokens");
    assert_eq!(reasoning.and_then(StreamValue::as_i64), Some(4));
    assert_endpoint_attempt(&router, TEXT_MODEL, false, AttemptLeg::Async).await;
    let tokens = router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm);
    assert_eq!(tokens, Some(12));
}

#[tokio::test]
async fn endpoint_text_stream_hidden_usage() {
    Python::initialize();
    let upstream = complete_sse(&text_stream_body("", false));
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", upstream.address));
    let args = r#"{"model":"g","prompt":"cat","stream":true}"#;
    let (router, result) = run_async_text(assembly, args).await;
    let fields = result.unwrap();
    let hidden = fields.get("_hidden_params").unwrap();
    assert_eq!(object_field(hidden, "usage"), None);
    assert_text_reply(&fields, TextReply::Chunks(None), 9);
    assert_endpoint_attempt(&router, TEXT_MODEL, false, AttemptLeg::Async).await;
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm),
        Some(9)
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn endpoint_text_stream_clientside_credential() {
    Python::initialize();
    let upstream = complete_sse(&text_stream_body(TEXT_USAGE, false));
    let assembly = retrying_text(upstream.address);
    let args = r#"{"model":"g","prompt":"cat","stream":true,"api_key":"sk-override"}"#;
    let (router, result) = run_async_text(assembly, args).await;
    let fields = result.unwrap();
    let hidden = fields.get("_hidden_params").unwrap();
    let model_id = object_field(hidden, "model_id").and_then(as_text).unwrap();
    assert_credential_id(&router, model_id).await;
    let headers = object_field(hidden, "additional_headers").unwrap();
    assert_eq!(
        object_field(headers, "x-ratelimit-remaining-requests"),
        Some(&Json::Number(Number::from(10_i64)))
    );
    let request = upstream.finish().unwrap();
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-override")
    );
}

async fn assert_credential_id(router: &NativeRouter, model_id: &str) {
    use betterlite_router::deployment_identity::stable_id::generate_model_id;

    let source = router.endpoints.source.current().unwrap();
    let catalog = source.catalog_snapshot();
    let mut params = catalog.models.first().unwrap().litellm_params.clone();
    params.insert("api_key".to_owned(), Json::Text("sk-override".to_owned()));
    assert_eq!(model_id, generate_model_id("g", &params));
    assert!(!catalog.id_index.contains_key(model_id));
    assert_no_text_attempt(router).await;
    let counters = &router.caches.counters;
    assert_eq!(counters.successes_for_minute(model_id), 0);
    let keys = usage_keys(model_id, TEXT_MODEL, EndpointClock.now().to_utc());
    assert_eq!(counters.read(&keys.rpm), None);
    assert_eq!(counters.read(&keys.tpm), None);
}

#[rstest]
#[case::unlimited("", r#",{"model_name":"g","litellm_params":{"model":"openai/gpt-3.5-turbo-instruct","api_key":"sk-sibling","order":2,"rpm":10},"model_info":{"id":"sibling"}}"#, "", None)]
#[case::stale(
    r#","rpm":10"#,
    "",
    r#","metadata":{"_litellm_router_usage_counted_tokens":0}"#,
    Some(1)
)]
#[tokio::test]
async fn endpoint_text_stream_pending_rpm(
    #[case] limit: &str,
    #[case] sibling: &str,
    #[case] metadata: &str,
    #[case] stored: Option<i64>,
) {
    Python::initialize();
    let upstream = complete_sse(&text_stream_body(TEXT_USAGE, false));
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{TEXT_MODEL}","api_base":"http://{}/v1","api_key":"sk-test","order":1{limit}}},"model_info":{{"id":"first"}}}}{sibling}]}}"#,
        upstream.address
    );
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{metadata}}}"#);
    let (router, result) = run_async_text(assemble_endpoints(&settings), &args).await;
    let fields = result.unwrap();
    let hidden = fields.get("_hidden_params").unwrap();
    assert_eq!(
        object_field(hidden, "model_id").and_then(as_text),
        Some("first")
    );
    let headers = object_field(hidden, "additional_headers").unwrap();
    let remaining = 10_i64.checked_sub(stored.unwrap_or_default()).unwrap();
    assert_eq!(
        object_field(headers, "x-ratelimit-remaining-requests"),
        Some(&Json::Number(Number::from(remaining)))
    );
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(TEXT_MODEL).rpm),
        stored
    );
    upstream.finish().unwrap();
}

#[rstest]
#[case::configured("")]
#[case::override_key(r#","api_key":"sk-override""#)]
#[tokio::test]
async fn endpoint_text_stream_buffered_options(#[case] credential: &str) {
    Python::initialize();
    let body = r#"{"id":"cmpl-1","object":"text_completion","model":"gpt-3.5-turbo-instruct","created":1,"choices":[{"index":0,"text":"hi","finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}}"#;
    let response = reply("200 OK", &[("content-type", "application/json")], body);
    let upstream = serve(response, Duration::ZERO).unwrap();
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", upstream.address));
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":false{credential}}}"#);
    let (router, result) = run_async_text(assembly, &args).await;
    let fields = result.unwrap();
    let hidden = fields.get("_hidden_params").unwrap();
    let model_id = object_field(hidden, "model_id").and_then(as_text).unwrap();
    if credential.is_empty() {
        assert_eq!(model_id, "first");
        assert_endpoint_attempt(&router, TEXT_MODEL, false, AttemptLeg::Async).await;
    } else {
        assert_credential_id(&router, model_id).await;
    }
    upstream.finish().unwrap();
}

#[rstest]
#[case::included("", false, TextReply::Chunks(Some(12)))]
#[case::overridden(HIDE_USAGE, false, TextReply::Chunks(None))]
#[case::complete("", true, TextReply::Complete)]
#[case::complete_override(r#","complete_response":false"#, true, TextReply::Chunks(Some(12)))]
#[tokio::test]
async fn endpoint_text_stream_deployment_options(
    #[case] call_options: &str,
    #[case] complete: bool,
    #[case] reply: TextReply,
) {
    Python::initialize();
    let upstream = complete_sse(&text_stream_body(TEXT_USAGE, false));
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{TEXT_MODEL}","api_base":"http://{}/v1","api_key":"sk-test","stream_options":{{"include_usage":true}},"complete_response":{complete}}},"model_info":{{"id":"first"}}}}]}}"#,
        upstream.address
    );
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{call_options}}}"#);
    let (_router, result) = run_async_text(assemble_endpoints(&settings), &args).await;
    let fields = result.unwrap();
    assert_text_reply(&fields, reply, 12);
    if let Some(hidden) = fields.get("_hidden_params") {
        assert_eq!(object_field(hidden, "usage"), None);
    }
    let request = upstream.finish().unwrap();
    let body = arguments(&request.body);
    let options = body.get("stream_options").unwrap();
    assert_eq!(
        object_field(options, "include_usage"),
        Some(&Json::Bool(call_options != HIDE_USAGE))
    );
}

fn duration_assembly(address: SocketAddr, limit: &str, model: &str) -> (Assembled, RouterCaches) {
    use betterlite_config::api::responses_stream_primitives::STREAM_DURATION_ENV;

    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{model}","api_base":"http://{address}/v1","api_key":"sk-test","rpm":10}},"model_info":{{"id":"first"}}}}]}}"#
    );
    let environment = BTreeMap::from([(STREAM_DURATION_ENV.to_owned(), limit.to_owned())]);
    let config = parse_with_environment(&settings, environment).unwrap();
    let caches = RouterCaches::new(&config.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let scheduler = request_scheduler(&config.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let assembled = assemble(AssemblyInput {
        pricing: Arc::default(),
        config,
        client: outbound_client(&BTreeMap::new()).unwrap(),
        caches: caches.clone(),
        tool_calls: Arc::new(NativeToolCalls::new().unwrap()),
        scheduler,
        clock: Arc::new(EndpointClock),
        runtime: get_runtime().handle().clone(),
    })
    .unwrap();
    (assembled, caches)
}

#[rstest]
#[case::text(TEXT_MODEL, text_stream_body("", false))]
#[case::chat(CHAT_MODEL, RELAY_STREAM.replace(r#""stop""#, "null"))]
#[case::late_usage(TEXT_MODEL, text_stream_body(TEXT_USAGE, true))]
#[tokio::test]
async fn endpoint_text_stream_duration_limit(#[case] model: &str, #[case] body: String) {
    use futures_util::future::join;
    Python::initialize();
    let listener = AsyncListener::bind("127.0.0.1:0").await.unwrap();
    let assembly = duration_assembly(listener.local_addr().unwrap(), "0.1", model);
    let args = r#"{"model":"g","prompt":"cat","stream":true,"timeout":1}"#;
    let tail = body.find(TEXT_USAGE);
    let upstream = async {
        let boundary = tail.unwrap_or_else(|| body.find("\n\n").unwrap().saturating_add(2));
        let (first, rest) = body.split_at(boundary);
        let mut socket = begin_text_reply(&listener, first, body.len()).await;
        sleep(Duration::from_millis(200)).await;
        socket.write_all(rest.as_bytes()).await.unwrap();
    };
    let ((), (router, result)) = timeout(
        Duration::from_secs(10),
        join(upstream, run_async_text(assembly, args)),
    )
    .await
    .unwrap();
    if tail.is_some() {
        let fields = result.unwrap();
        let raw = fields.get("finish_usage").and_then(as_text).unwrap();
        let usage: TextUsage = serde_json::from_str(raw).unwrap();
        assert_eq!(usage.total_tokens, 12);
        assert_eq!(router.caches.counters.successes_for_minute("first"), 1);
        return;
    }
    let payload = text_error_payload(
        &result.unwrap_err(),
        "Stream exceeded max streaming duration",
    );
    assert_text_error(&payload, "Timeout", 408, "");
    assert_eq!(router.caches.counters.successes_for_minute("first"), 0);
    assert_eq!(router.caches.counters.read(&endpoint_keys(model).tpm), None);
}

#[rstest]
#[case::reported(text_stream_body(TEXT_USAGE, false), Some(12))]
#[case::done_only("data: [DONE]\n\n".to_owned(), None)]
fn endpoint_text_stream_usage_timeout(#[case] body: String, #[case] total: Option<i64>) {
    Python::initialize();
    let operation = async move {
        let upstream = complete_sse(&body);
        let (assembled, caches) = duration_assembly(upstream.address, "0.25", TEXT_MODEL);
        let router = from_assembled(assembled, caches).unwrap();
        let endpoints = NativeRouterEndpoints::new(&router).unwrap();
        let args =
            format!(r#"{{"model":"g","prompt":"cat","stream":true,"timeout":1{SHOW_USAGE}}}"#);
        let request = endpoints.0.parse("atext_completion", &args)?;
        let stream = endpoints.0.run(request).await?;
        let mut stopped = false;
        loop {
            let item = read_text_chunk(&stream).await?;
            let raw = Python::attach(|py| item.extract::<String>(py))?;
            let chunk: StreamChunk = serde_json::from_str(&raw).unwrap();
            if stopped {
                assert_eq!(chunk.usage.map(|usage| usage.total_tokens), total);
                break;
            }
            let choice = chunk.choices.first().unwrap();
            stopped = choice.finish_reason.as_deref() == Some("stop");
        }
        sleep(Duration::from_millis(400)).await;
        let error = read_text_chunk(&stream).await.unwrap_err();
        let payload = text_error_payload(&error, "Stream exceeded max streaming duration");
        assert_text_error(&payload, "Timeout", 408, "");
        assert_failed_text(&router).await;
        upstream.finish().unwrap();
        Ok(())
    };
    Python::attach(|py| run(py, operation)).unwrap();
}

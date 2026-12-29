#[rstest]
#[case::calculated("", "0.0000225")]
#[case::reported(r#","cost":0.001"#, "0.001")]
#[tokio::test]
async fn endpoint_text_stream_details(#[case] cost: &str, #[case] expected: &str) {
    use betterlite_streaming::stream_chunk_shaping::usage_totals::resolve_provider_reported_cost;
    use rust_decimal::Decimal;
    let details = format!(
        r#""total_tokens":12,"prompt_tokens_details":{{"cached_tokens":2}},"completion_tokens_details":{{"reasoning_tokens":4}}{cost}"#
    );
    let usage = TEXT_USAGE.replace(r#""total_tokens":12"#, &details);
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
    let actual = resolve_provider_reported_cost(report.cost.as_ref().unwrap());
    assert_eq!(actual, Some(expected.parse::<Decimal>().unwrap()));
    assert_endpoint_attempt(&router, TEXT_MODEL, false, AttemptLeg::Async).await;
    let tokens = router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm);
    assert_eq!(tokens, Some(12));
}

#[rstest]
#[case::tokens(
    TEXT_MODEL,
    r#""input_cost_per_token":0.001,"output_cost_per_token":0.002,"cost_per_second":0.001"#,
    "",
    Some("0.021")
)]
#[case::zero(
    TEXT_MODEL,
    r#""input_cost_per_token":0,"output_cost_per_token":0"#,
    "",
    None
)]
#[case::duration(
    TEXT_MODEL,
    r#""input_cost_per_token":0,"output_cost_per_token":0,"cost_per_second":0.001"#,
    "",
    Some("positive")
)]
#[case::partial(
    "openai/custom-instruct",
    r#""input_cost_per_token":0.001"#,
    "",
    Some("0.003")
)]
#[case::input_only(TEXT_MODEL, r#""input_cost_per_token":0.1"#, "", Some("0.3"))]
#[case::output_only(TEXT_MODEL, r#""output_cost_per_token":0.2"#, "", Some("1.8"))]
#[case::caller_only(
    TEXT_MODEL,
    r#""stream":true"#,
    r#","input_cost_per_token":0.1"#,
    Some("0.0000225")
)]
#[case::caller_pair(
    TEXT_MODEL,
    r#""stream":true"#,
    r#","input_cost_per_token":0.1,"output_cost_per_token":0.2"#,
    Some("2.1")
)]
#[case::partial_duration(
    TEXT_MODEL,
    r#""input_cost_per_token":0.1,"cost_per_second":0.001"#,
    "",
    Some("0.3")
)]
#[tokio::test]
async fn endpoint_text_stream_deployment_price(
    #[case] model: &str,
    #[case] prices: &str,
    #[case] call_prices: &str,
    #[case] expected: Option<&str>,
) {
    use betterlite_streaming::stream_chunk_shaping::usage_totals::resolve_provider_reported_cost;
    use rust_decimal::Decimal;
    Python::initialize();
    let provider_model = model.strip_prefix("openai/").unwrap();
    let body = text_stream_body(TEXT_USAGE, true).replace("gpt-3.5-turbo-instruct", provider_model);
    let upstream = complete_sse(&body);
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{model}","api_base":"http://{}/v1","api_key":"sk-test",{prices}}},"model_info":{{"id":"first"}}}}]}}"#,
        upstream.address
    );
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{SHOW_USAGE}{call_prices}}}"#);
    let (_router, result) = run_async_text(assemble_endpoints(&settings), &args).await;
    let chunks = text_chunks(&result.unwrap());
    let usage = chunks.last().unwrap().usage.as_ref().unwrap();
    let cost = usage.cost.as_ref().and_then(resolve_provider_reported_cost);
    if expected == Some("positive") {
        assert!(cost.unwrap() > Decimal::ZERO);
    } else {
        assert_eq!(
            cost,
            expected.map(|value| value.parse::<Decimal>().unwrap())
        );
    }
    assert_eq!(usage.total_tokens, 12);
    upstream.finish().unwrap();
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

#[rstest]
#[case::catalog("davinci-002", "", "", None, "0.000024")]
#[case::custom(
    "davinci-002",
    r#","input_cost_per_token":0.1"#,
    r#","base_model":"babbage-002"#,
    None,
    "0.3"
)]
#[case::deployment_default("babbage-002", r#","base_model":"davinci-002"#, "", None, "0.000024")]
#[case::override_model("davinci-002", "", r#","base_model":"babbage-002"#, None, "0.0000048")]
#[case::prefixed("text-completion-openai/davinci-002", "", "", None, "0.000024")]
#[case::mixed_case("DavinCi-002", "", "", None, "0.000024")]
#[case::unmapped("unpriced", "", "", Some("davinci-002"), "0.000024")]
#[case::requested("unpriced", "", "", Some("unpriced-response"), "0.0000225")]
#[tokio::test]
async fn endpoint_text_stream_base_price(
    #[case] base: &str,
    #[case] params: &str,
    #[case] call: &str,
    #[case] reply_model: Option<&str>,
    #[case] expected: &str,
) {
    use betterlite_streaming::stream_chunk_shaping::usage_totals::resolve_provider_reported_cost;
    use rust_decimal::Decimal;

    Python::initialize();
    let standard = text_stream_body(TEXT_USAGE, false);
    let body = match reply_model {
        Some(name) => standard.replace("gpt-3.5-turbo-instruct", name),
        None => standard,
    };
    let upstream = complete_sse(&body);
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{TEXT_MODEL}","api_base":"http://{}/v1","api_key":"sk-test"{params}}},"model_info":{{"id":"first","base_model":"{base}"}}}}]}}"#,
        upstream.address
    );
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{SHOW_USAGE}{call}}}"#);
    let (_router, result) = run_async_text(assemble_endpoints(&settings), &args).await;
    let chunks = text_chunks(&result.unwrap());
    let usage = chunks.last().unwrap().usage.as_ref().unwrap();
    let cost = usage.cost.as_ref().and_then(resolve_provider_reported_cost);
    assert_eq!(cost, Some(expected.parse::<Decimal>().unwrap()));
    assert_eq!(usage.total_tokens, 12);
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
    assert_ne!(model_id, "first");
    let headers = object_field(hidden, "additional_headers").unwrap();
    assert_eq!(
        object_field(headers, "x-ratelimit-remaining-requests"),
        Some(&Json::Number(Number::from(10_i64)))
    );
    let keys = usage_keys(model_id, TEXT_MODEL, EndpointClock.now().to_utc());
    assert_eq!(router.caches.counters.read(&keys.rpm), None);
    assert_eq!(router.caches.counters.read(&keys.tpm), None);
    let configured = endpoint_keys(TEXT_MODEL);
    assert_eq!(router.caches.counters.read(&configured.rpm), None);
    assert_eq!(router.caches.counters.read(&configured.tpm), None);
    let request = upstream.finish().unwrap();
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-override")
    );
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

#[tokio::test]
async fn endpoint_text_stream_buffered_options() {
    Python::initialize();
    let body = r#"{"id":"cmpl-1","object":"text_completion","model":"gpt-3.5-turbo-instruct","created":1,"choices":[{"index":0,"text":"hi","finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}}"#;
    let response = reply("200 OK", &[("content-type", "application/json")], body);
    let upstream = serve(response, Duration::ZERO).unwrap();
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", upstream.address));
    let args = r#"{"model":"g","prompt":"cat","stream":false,"api_key":"sk-override","input_cost_per_token":1e100}"#;
    let (router, result) = run_async_text(assembly, args).await;
    let fields = result.unwrap();
    let hidden = fields.get("_hidden_params").unwrap();
    assert_eq!(
        object_field(hidden, "model_id").and_then(as_text),
        Some("first")
    );
    assert_endpoint_attempt(&router, TEXT_MODEL, false, AttemptLeg::Async).await;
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

#[test]
fn endpoint_text_stream_duration() {
    use super::provider::text_stream::duration::cost;
    use rust_decimal::Decimal;

    let elapsed = Duration::new(1, 250_500_000);
    let price = cost(Decimal::from(2_u8), elapsed).unwrap();
    assert_eq!(price, Some(Decimal::new(2501, 3)));
}

fn duration_assembly(address: SocketAddr, limit: &str) -> (Assembled, RouterCaches) {
    use betterlite_config::api::responses_stream_primitives::STREAM_DURATION_ENV;

    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{TEXT_MODEL}","api_base":"http://{address}/v1","api_key":"sk-test","rpm":10}},"model_info":{{"id":"first"}}}}]}}"#
    );
    let environment = BTreeMap::from([(STREAM_DURATION_ENV.to_owned(), limit.to_owned())]);
    let config = parse_with_environment(&settings, environment).unwrap();
    let caches = RouterCaches::new(&config.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let scheduler = request_scheduler(&config.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let assembled = assemble(AssemblyInput {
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

#[tokio::test]
async fn endpoint_text_stream_duration_limit() {
    use futures_util::future::join;
    Python::initialize();
    let listener = AsyncListener::bind("127.0.0.1:0").await.unwrap();
    let assembly = duration_assembly(listener.local_addr().unwrap(), "0.1");
    let args = r#"{"model":"g","prompt":"cat","stream":true,"timeout":1}"#;
    let upstream = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert_ne!(socket.read(&mut [0_u8; 4096]).await.unwrap(), 0);
        let body = text_stream_body("", false);
        let (first, rest) = body.split_once("\n\n").unwrap();
        let start = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{first}\n\n",
            body.len()
        );
        socket.write_all(start.as_bytes()).await.unwrap();
        sleep(Duration::from_millis(200)).await;
        socket.write_all(rest.as_bytes()).await.unwrap();
    };
    let (_, (router, result)) = timeout(
        Duration::from_secs(10),
        join(upstream, run_async_text(assembly, args)),
    )
    .await
    .unwrap();
    let payload = text_error_payload(
        &result.unwrap_err(),
        "Stream exceeded max streaming duration",
    );
    assert_text_error(&payload, "Timeout", 408, "");
    assert_eq!(router.caches.counters.successes_for_minute("first"), 0);
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm),
        None
    );
}

#[test]
fn endpoint_text_stream_usage_timeout() {
    Python::initialize();
    let operation = async {
        let upstream = complete_sse(&text_stream_body(TEXT_USAGE, false));
        let (assembled, caches) = duration_assembly(upstream.address, "0.25");
        let router = from_assembled(assembled, caches).unwrap();
        let endpoints = NativeRouterEndpoints::new(&router).unwrap();
        let args =
            format!(r#"{{"model":"g","prompt":"cat","stream":true,"timeout":1{SHOW_USAGE}}}"#);
        let request = endpoints.0.parse("atext_completion", &args)?;
        let stream = endpoints.0.run(request).await?;
        loop {
            let item = read_text_chunk(&stream).await?;
            let raw = Python::attach(|py| item.extract::<String>(py))?;
            let chunk: StreamChunk = serde_json::from_str(&raw).unwrap();
            if let Some(usage) = chunk.usage {
                assert_eq!(usage.total_tokens, 12);
                break;
            }
        }
        sleep(Duration::from_millis(400)).await;
        let error = read_text_chunk(&stream).await.unwrap_err();
        let payload = text_error_payload(&error, "Stream exceeded max streaming duration");
        assert_text_error(&payload, "Timeout", 408, "");
        assert_eq!(
            router.caches.counters.read(&endpoint_keys(TEXT_MODEL).rpm),
            None
        );
        assert_eq!(
            router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm),
            None
        );
        upstream.finish().unwrap();
        Ok(())
    };
    Python::attach(|py| run(py, operation)).unwrap();
}

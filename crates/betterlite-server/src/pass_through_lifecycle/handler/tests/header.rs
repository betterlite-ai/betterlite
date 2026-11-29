#[tokio::test]
async fn header_custom_headers_use_the_target_url() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.custom.set_headers(custom_map(&[("x-custom", "v")]));
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/json?a=1")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    assert_eq!(reply.headers.get("x-custom"), Some(&"v".to_owned()));
    let call_id = harness.call_id();
    assert_eq!(
        harness.custom.calls(),
        vec![(call_id, Some(format!("{base}/json?a=1")))]
    );
}

#[tokio::test]
async fn header_hook_headers_win_over_custom_headers() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness
        .custom
        .set_headers(custom_map(&[("x-tag", "custom")]));
    harness
        .hooks
        .set_header_reply(custom_map(&[("x-tag", "hook"), ("x-hook", "yes")]));
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.headers.get("x-tag"), Some(&"hook".to_owned()));
    assert_eq!(reply.headers.get("x-hook"), Some(&"yes".to_owned()));
}

#[tokio::test]
async fn header_excluded_upstream_headers_are_dropped() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert!(!reply.headers.contains_key("content-length"));
    assert!(!reply.headers.contains_key("transfer-encoding"));
}

#[tokio::test]
async fn header_success_reply_keeps_the_upstream_call_id_header() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings_with_error_call_id());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/json-call")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    assert_eq!(
        reply.headers.get("x-litellm-call-id"),
        Some(&"upstream-call".to_owned())
    );
    let body = collect(reply.body).await;
    let parsed = json(&body_text(body));
    let Json::Object(fields) = parsed else {
        panic!("the body should be an object");
    };
    assert!(!fields.contains_key("litellm_call_id"));
}

#[tokio::test]
async fn header_invalid_custom_header_is_skipped() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness
        .custom
        .set_headers(custom_map(&[("bad header", "v")]));
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    assert!(!reply.headers.contains_key("bad header"));
}

#[tokio::test]
async fn header_hook_error_raises_the_mapped_exception() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.hooks.fail_header_hook();
    let handler = harness.handler(settings());
    let Err(error) = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
    else {
        panic!("the header hook error should fail the request");
    };
    assert_eq!(error.message, HOOK_MESSAGE);
    assert_eq!(error.code, "500");
    assert_eq!(harness.hooks.failures().len(), 1);
}

#[test]
fn header_merged_custom_headers_build_the_litellm_map() {
    let merged = MergedCustomHeaders {
        timing: DetailedTiming { enabled: false },
    };
    let key = auth_from(r#"{"spend":2.5,"api_key":"sk-test","tpm_limit":7}"#);
    let headers = merged.custom_headers(&key, "call-1", Some("https://api.example.test/v1?q=1"));
    assert_eq!(headers.get("x-litellm-call-id"), Some(&"call-1".to_owned()));
    assert_eq!(
        headers.get("x-litellm-model-api-base"),
        Some(&"https://api.example.test/v1".to_owned())
    );
    assert_eq!(headers.get("x-litellm-key-spend"), Some(&"2.5".to_owned()));
    assert_eq!(
        headers.get("x-litellm-key-tpm-limit"),
        Some(&"7".to_owned())
    );
}

#[tokio::test]
async fn header_hook_sees_the_request_headers_and_body() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let mut incoming = request("{}");
    incoming.headers = header_map(&[("x-request", "req")]);
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &incoming, &auth())
        .await
        .expect("a reply");
    let calls = harness.hooks.header_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]
            .request_headers
            .get("x-request")
            .and_then(|value| value.to_str().ok()),
        Some("req")
    );
    assert!(calls[0].data.is_empty());
    drop(reply.body);
}

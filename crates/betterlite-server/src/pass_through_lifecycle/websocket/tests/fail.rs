#[tokio::test]
async fn fail_a_rejected_upgrade_uses_the_rejected_reason() {
    let harness = Harness::new();
    harness.connector.reject(403);
    harness.run(&args()).await.unwrap();
    let failure = harness.hooks.failure();
    assert_eq!(
        cause_text(&failure.cause),
        "server rejected WebSocket connection: HTTP 403"
    );
    assert_eq!(
        harness.client.closes(),
        vec![(1011, "Upstream connection rejected".to_owned())]
    );
    assert!(failure.payload.contains_key("litellm_params"));
    assert!(failure.payload.contains_key("litellm_logging_obj"));
    assert_eq!(harness.queue.job_count(), 0);
}

#[tokio::test]
async fn fail_an_unexpected_connect_error_uses_the_unexpected_reason() {
    let harness = Harness::new();
    harness.connector.fail("connection refused");
    harness.run(&args()).await.unwrap();
    let failure = harness.hooks.failure();
    assert_eq!(cause_text(&failure.cause), "connection refused");
    assert_eq!(
        harness.client.closes(),
        vec![(1011, "WebSocket passthrough error".to_owned())]
    );
    assert!(!harness.events().contains(&"success".to_owned()));
}

#[tokio::test]
async fn fail_an_invalid_target_url_is_never_connected() {
    let harness = Harness::new();
    let mut request = args();
    request.target = "not a url".to_owned();
    harness.run(&request).await.unwrap();
    let failure = harness.hooks.failure();
    assert_eq!(cause_text(&failure.cause), "relative URL without a base");
    assert!(harness.connector.calls().is_empty());
    assert_eq!(
        harness.client.closes(),
        vec![(1011, "WebSocket passthrough error".to_owned())]
    );
}

#[tokio::test]
async fn fail_an_invalid_upstream_header_is_never_connected() {
    let harness = Harness::new();
    let mut request = args();
    request.custom_headers = custom_headers(&[("bad header", "value")]);
    harness.run(&request).await.unwrap();
    let failure = harness.hooks.failure();
    assert!(cause_text(&failure.cause).starts_with("the upstream header is not valid"));
    assert!(harness.connector.calls().is_empty());
}

#[tokio::test]
async fn fail_a_failure_hook_error_returns_after_the_final_close() {
    let harness = Harness::new();
    harness.hooks.fail_failure();
    harness.connector.reject(403);
    let outcome = harness.run(&args()).await;
    match outcome {
        Err(WebSocketRelayError::FailureHook(error)) => {
            assert_eq!(format!("{error}"), "the pass-through hook failed");
        }
        other => panic!("expected FailureHook, got {other:?}"),
    }
    assert_eq!(harness.client.closes(), vec![(1000, String::new())]);
}

#[tokio::test]
async fn fail_the_trace_is_cut_to_one_hundred_lines() {
    let harness = Harness::new();
    let message = (0_i32..150_i32)
        .map(|line| format!("line {line}"))
        .collect::<Vec<String>>()
        .join("\n");
    harness.connector.fail(&message);
    harness.run(&args()).await.unwrap();
    let trace = harness
        .hooks
        .failure()
        .trace
        .expect("the traceback is sent");
    assert_eq!(trace.lines().count(), 100);
    assert_eq!(trace.lines().last(), Some("line 99"));
}

#[tokio::test]
async fn fail_the_payload_carries_the_vertex_model_and_provider() {
    let harness = Harness::new();
    harness.client.push_text(CLIENT_SETUP);
    harness.upstream.push_error("socket died");
    harness.run(&vertex_args()).await.unwrap();
    let payload = as_json(&harness.hooks.failure().payload);
    let fields = object(&payload);
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text("gemini-live".to_owned()))
    );
    assert_eq!(
        fields.get("custom_llm_provider"),
        Some(&Json::Text("vertex_ai-language-models".to_owned()))
    );
    let logging = object(fields.get("litellm_logging_obj").unwrap());
    let details = object(logging.get("model_call_details").unwrap());
    assert_eq!(
        details.get("custom_llm_provider"),
        Some(&Json::Text("vertex_ai".to_owned()))
    );
}

#[tokio::test]
async fn fail_a_close_error_is_logged_and_the_session_survives() {
    let harness = Harness::new();
    harness.client.fail_close("close failed");
    harness.connector.reject(403);
    harness.run(&args()).await.unwrap();
    assert_eq!(
        harness.client.closes(),
        vec![
            (1011, "Upstream connection rejected".to_owned()),
            (1000, String::new())
        ]
    );
}

#[tokio::test]
async fn fail_a_logging_setup_error_takes_the_unexpected_arm() {
    let harness = Harness::new();
    harness.factory.fail();
    harness.run(&args()).await.unwrap();
    let failure = harness.hooks.failure();
    assert!(
        cause_text(&failure.cause)
            .starts_with("the pass-through logging object could not be prepared")
    );
    assert!(failure.payload.is_empty());
    assert!(harness.connector.calls().is_empty());
    assert_eq!(
        harness.client.closes(),
        vec![(1011, "WebSocket passthrough error".to_owned())]
    );
}

#[tokio::test]
async fn fail_a_success_hook_error_runs_the_failure_arm() {
    let harness = Harness::new();
    harness.hooks.fail_success();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.queue.job_count(), 1);
    assert_eq!(harness.binder.binds().len(), 1);
    assert_eq!(
        cause_text(&harness.hooks.failure().cause),
        "the pass-through hook failed: boom"
    );
    assert_eq!(
        harness.client.closes(),
        vec![(1011, "WebSocket passthrough error".to_owned())]
    );
}

#[tokio::test]
async fn fail_an_already_closed_client_gets_no_failure_close() {
    let harness = Harness::new();
    harness
        .client
        .set_states(WebSocketState::Disconnected, WebSocketState::Disconnected);
    harness.connector.reject(403);
    harness.run(&args()).await.unwrap();
    assert!(harness.client.closes().is_empty());
    assert!(harness.hooks.failure_seen());
}

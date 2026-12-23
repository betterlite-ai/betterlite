#[tokio::test]
async fn sse_detected_stream_relays_the_body() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/sse")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    assert!(is_stream(&reply.body));
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), "data: one\n\ndata: two\n\n");
}

#[tokio::test]
async fn sse_detected_stream_sets_the_logging_state() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/sse")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(harness.stream_flag(), Some(true));
    assert_eq!(harness.details().get("stream"), Some(&Json::Bool(true)));
    drop(reply.body);
}

#[tokio::test]
async fn sse_reply_headers_carry_the_call_id_and_drop_hop_headers() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/sse")), &request("{}"), &auth())
        .await
        .expect("a reply");
    let call_id = harness.call_id();
    assert_eq!(reply.headers.get("x-litellm-call-id"), Some(&call_id),);
    assert_eq!(reply.headers.get("x-upstream"), Some(&"sse".to_owned()));
    assert_eq!(
        reply.headers.get("content-type"),
        Some(&"text/event-stream".to_owned())
    );
    assert!(!reply.headers.contains_key("content-length"));
    drop(reply.body);
}

#[tokio::test]
async fn sse_reply_headers_take_the_hook_update() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness
        .hooks
        .set_header_reply(custom_map(&[("x-upstream", "hook"), ("x-hook", "yes")]));
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/sse")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.headers.get("x-upstream"), Some(&"hook".to_owned()));
    assert_eq!(reply.headers.get("x-hook"), Some(&"yes".to_owned()));
    let calls = harness.hooks.header_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status, 200);
    assert!(calls[0].data.is_empty());
    drop(reply.body);
}

#[tokio::test]
async fn sse_upstream_error_reports_the_failure_with_usage() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/sse-error")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    assert_eq!(reply.status, 500);
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), "data: boom\n\n");
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    match &failures[0].cause {
        FailureCause::Http(error) => assert_eq!(error.status, 500),
        other @ (FailureCause::ModifyResponse(_)
        | FailureCause::Proxy(_)
        | FailureCause::Other(_)) => {
            panic!("the failure should be an Http exception, got {other:?}");
        }
    }
    let payload = object_json(&failures[0].request_data);
    match field(&payload, "response_cost") {
        Json::Number(cost) => assert_eq!(cost.as_f64(), Some(0.004_f64)),
        other @ (Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            panic!("response_cost should be a number, got {other:?}");
        }
    }
    let usage = field(&payload, "combined_usage_object");
    match field(usage, "total_tokens") {
        Json::Number(tokens) => assert_eq!(tokens.as_i64(), Some(11_i64)),
        other @ (Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            panic!("total_tokens should be a number, got {other:?}");
        }
    }
}

#[tokio::test]
async fn sse_midstream_error_calls_the_failure_hook() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/sse-broken")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    let (partial, message) = collect_failure(reply.body).await;
    assert_eq!(body_text(partial), "data: one\n\n");
    assert!(!message.is_empty());
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    match &failures[0].cause {
        FailureCause::Other(_) => {}
        other @ (FailureCause::ModifyResponse(_)
        | FailureCause::Http(_)
        | FailureCause::Proxy(_)) => {
            panic!("the mid-stream failure should be an Other cause, got {other:?}");
        }
    }
    assert!(
        failures[0]
            .traceback
            .as_deref()
            .is_some_and(|text| !text.is_empty())
    );
}

#[tokio::test]
async fn sse_keepalive_gets_the_configured_interval() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings_with_ping(0.5_f64));
    let reply = handler
        .handle(&args(&endpoint(&base, "/sse")), &request("{}"), &auth())
        .await
        .expect("a reply");
    let calls = harness.keepalive.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, Some(0.5_f64));
    assert_eq!(
        calls[0].1.get("content-type"),
        Some(&HeaderValue::from_static("text/event-stream"))
    );
    drop(reply.body);
}

#[tokio::test]
async fn sse_keepalive_interval_is_absent_without_the_setting() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/sse")), &request("{}"), &auth())
        .await
        .expect("a reply");
    let calls = harness.keepalive.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, None);
    drop(reply.body);
}

#[tokio::test]
async fn sse_success_stream_logs_through_the_chunk_processor() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let target = endpoint(&base, "/sse");
    let reply = handler
        .handle(&args(&target), &request("{}"), &auth())
        .await
        .expect("a reply");
    let body = collect(reply.body).await;
    assert_eq!(harness.queue.len(), 1);
    assert_eq!(harness.queue.kinds(), vec![StreamJobKind::Success]);
    harness.queue.run_all().await;
    let calls = harness.route.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].url_route, target);
    assert_eq!(calls[0].raw_bytes.concat(), body);
    assert_eq!(calls[0].endpoint_type, StreamEndpointType::Generic);
    assert_eq!(calls[0].request_body, Some(json("{}")));
    assert!(calls[0].end_time >= calls[0].start_time);
}

#[tokio::test]
async fn sse_error_status_enqueues_no_success_job() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/sse-error")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    let _body = collect(reply.body).await;
    assert_eq!(harness.queue.len(), 0);
}

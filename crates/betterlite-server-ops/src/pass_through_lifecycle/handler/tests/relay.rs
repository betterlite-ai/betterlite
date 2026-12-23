#[tokio::test]
async fn relay_returns_the_upstream_body_as_a_stream() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/plain")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    assert!(is_stream(&reply.body));
    assert_eq!(
        reply.headers.get("content-type"),
        Some(&"text/plain".to_owned())
    );
    assert_eq!(reply.headers.get("x-upstream"), Some(&"text".to_owned()));
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), "hello relay");
}

#[tokio::test]
async fn relay_enqueues_logging_only_after_the_client_drops_it() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/plain")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(harness.queue.len(), 0);
    drop(reply.body);
    assert_eq!(harness.queue.len(), 1);
    assert_eq!(harness.queue.kinds(), vec![StreamJobKind::Success]);
    assert_eq!(harness.binder.calls(), 1);
}

#[tokio::test]
async fn relay_completion_carries_the_relayed_exchange() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let target = endpoint(&base, "/plain");
    let reply = handler
        .handle(
            &args(&target),
            &request(r#"{"model":"relay-model"}"#),
            &auth(),
        )
        .await
        .expect("a reply");
    drop(reply.body);
    assert_eq!(harness.queue.run_all().await, 1);
    let records = harness.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status_code, 200);
    assert_eq!(records[0].url_route, target);
    assert_eq!(records[0].request_method, "POST");
    assert!(!records[0].cache_hit);
    assert_eq!(records[0].result, "");
    let request_body = object_json(&records[0].request_body);
    assert_eq!(
        field(&request_body, "model"),
        &Json::Text("relay-model".to_owned())
    );
    assert_eq!(harness.dispatch_count(), 1);
}

#[tokio::test]
async fn relay_custom_headers_use_the_target_url() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.custom.set_headers(custom_map(&[("x-custom", "v")]));
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/plain?q=1")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    assert_eq!(reply.headers.get("x-custom"), Some(&"v".to_owned()));
    let call_id = harness.call_id();
    assert_eq!(
        harness.custom.calls(),
        vec![(call_id, Some(format!("{base}/plain?q=1")))]
    );
    drop(reply.body);
}

#[tokio::test]
async fn relay_hook_headers_win_over_custom_headers() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness
        .custom
        .set_headers(custom_map(&[("x-upstream", "custom")]));
    harness
        .hooks
        .set_header_reply(custom_map(&[("x-upstream", "hook"), ("x-hook", "yes")]));
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/plain")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.headers.get("x-upstream"), Some(&"hook".to_owned()));
    assert_eq!(reply.headers.get("x-hook"), Some(&"yes".to_owned()));
    drop(reply.body);
}

#[tokio::test]
async fn relay_drops_the_hop_headers() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/plain")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert!(!reply.headers.contains_key("content-length"));
    assert!(!reply.headers.contains_key("transfer-encoding"));
    drop(reply.body);
}

#[tokio::test]
async fn relay_preserves_a_created_status() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/created")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 201);
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), "made");
}

#[tokio::test]
async fn relay_without_a_logging_state_still_streams() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.factory.empty_slot();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/plain")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert!(is_stream(&reply.body));
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), "hello relay");
    assert_eq!(harness.queue.len(), 0);
    assert_eq!(harness.binder.calls(), 0);
}

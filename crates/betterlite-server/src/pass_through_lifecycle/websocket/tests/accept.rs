#[tokio::test]
async fn accept_true_accepts_the_client_first() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.client.accepts(), 1);
    assert_eq!(harness.events()[0], "accept");
}

#[tokio::test]
async fn accept_false_skips_the_accept() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    let mut request = args();
    request.accept_websocket = false;
    harness.run(&request).await.unwrap();
    assert_eq!(harness.client.accepts(), 0);
    assert_eq!(
        harness.events(),
        vec!["logging", "pre", "connect", "submit", "bind", "success"]
    );
}

#[tokio::test]
async fn accept_error_returns_accept_and_runs_nothing() {
    let harness = Harness::new();
    harness.client.fail_accept("not accepted");
    let outcome = harness.run(&args()).await;
    match outcome {
        Err(WebSocketRelayError::Accept(message)) => assert_eq!(message, "not accepted"),
        other => panic!("expected Accept, got {other:?}"),
    }
    assert_eq!(harness.events(), vec!["accept".to_owned()]);
    assert!(harness.factory.specs().is_empty());
    assert!(harness.connector.calls().is_empty());
    assert!(harness.client.closes().is_empty());
}

#[tokio::test]
async fn accept_custom_headers_reach_the_connector() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    let mut request = args();
    request.custom_headers = custom_headers(&[("Authorization", "Bearer sk-provider")]);
    harness.run(&request).await.unwrap();
    assert_eq!(harness.connector.headers(), request.custom_headers);
}

#[tokio::test]
async fn accept_forward_headers_add_the_goog_project_header() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.client.set_headers(headers(&[
        ("x-goog-user-project", "quota-project"),
        ("x-other", "ignored"),
    ]));
    let mut request = args();
    request.forward_headers = true;
    harness.run(&request).await.unwrap();
    let forwarded = harness.connector.headers();
    assert_eq!(
        forwarded.get("x-goog-user-project").map(String::as_str),
        Some("quota-project")
    );
    assert!(!forwarded.contains_key("x-other"));
}

#[tokio::test]
async fn accept_forward_headers_keep_a_custom_case_key_apart() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness
        .client
        .set_headers(headers(&[("x-goog-user-project", "forwarded")]));
    let mut request = args();
    request.forward_headers = true;
    request.custom_headers = custom_headers(&[("X-Goog-User-Project", "custom")]);
    harness.run(&request).await.unwrap();
    let sent = harness.connector.headers();
    assert_eq!(
        sent.get("X-Goog-User-Project").map(String::as_str),
        Some("custom")
    );
    assert_eq!(
        sent.get("x-goog-user-project").map(String::as_str),
        Some("forwarded")
    );
}

#[tokio::test]
async fn accept_without_forward_keeps_client_headers_out() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness
        .client
        .set_headers(headers(&[("x-goog-user-project", "quota-project")]));
    harness.run(&args()).await.unwrap();
    assert!(harness.connector.headers().is_empty());
}

#[tokio::test]
async fn accept_parent_span_becomes_the_traceparent_header() {
    let harness = Harness::with_auth(auth_with_parent_span());
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(
        harness
            .connector
            .headers()
            .get("traceparent")
            .map(String::as_str),
        Some(TRACEPARENT)
    );
}

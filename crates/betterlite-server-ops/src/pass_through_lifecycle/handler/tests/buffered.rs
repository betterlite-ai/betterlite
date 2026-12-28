#[tokio::test]
async fn buffered_returns_the_json_body_unchanged() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    assert!(is_bytes(&reply.body));
    assert_eq!(
        reply.headers.get("content-type"),
        Some(&"application/json".to_owned())
    );
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), r#"{"id":"resp-1","ok":true}"#);
}

#[tokio::test]
async fn buffered_success_enqueues_one_job_and_binds() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    assert_eq!(harness.queue.len(), 1);
    assert_eq!(harness.queue.kinds(), vec![StreamJobKind::Success]);
    assert_eq!(harness.binder.calls(), 1);
}

#[tokio::test]
async fn buffered_error_status_enqueues_nothing() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/error-json")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    assert_eq!(reply.status, 400);
    drop(reply.body);
    assert_eq!(harness.queue.len(), 0);
    assert_eq!(harness.binder.calls(), 0);
}

#[tokio::test]
async fn buffered_error_reports_the_upstream_failure() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/error-json")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    drop(reply.body);
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    match &failures[0].cause {
        FailureCause::Http(error) => assert_eq!(error.status, 400),
        other @ (FailureCause::ModifyResponse(_)
        | FailureCause::Proxy(_)
        | FailureCause::Other(_)) => {
            panic!("the failure should be an Http exception, got {other:?}");
        }
    }
    let payload = object_json(&failures[0].request_data);
    assert_eq!(
        field(&payload, "response_body"),
        &json(r#"{"error":{"message":"bad upstream"}}"#)
    );
}

#[tokio::test]
async fn buffered_error_body_gets_the_emitted_call_id() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings_with_error_call_id());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/error-json")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    let body = collect(reply.body).await;
    let parsed = json(&body_text(body));
    assert_eq!(
        field(&parsed, "litellm_call_id"),
        &Json::Text("upstream-call".to_owned())
    );
    assert_eq!(
        field(&parsed, "error"),
        &json(r#"{"message":"bad upstream"}"#)
    );
}

#[tokio::test]
async fn buffered_error_body_keeps_its_text_without_the_setting() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/error-json")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), r#"{"error":{"message":"bad upstream"}}"#);
}

#[tokio::test]
async fn buffered_success_body_gets_no_call_id() {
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
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), r#"{"id":"resp-1","ok":true}"#);
}

#[tokio::test]
async fn buffered_scalar_error_body_is_not_rewritten() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings_with_error_call_id());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/error-scalar")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    assert_eq!(reply.status, 400);
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), "\"oops\"");
}

#[tokio::test]
async fn buffered_non_json_body_is_returned_as_is() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/not-json")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    assert_eq!(harness.queue.len(), 1);
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), "not json");
}

#[tokio::test]
async fn buffered_empty_body_is_returned_as_is() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/empty")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    let body = collect(reply.body).await;
    assert!(body.is_empty());
}

#[tokio::test]
async fn buffered_without_a_logging_state_still_replies() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.factory.empty_slot();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), r#"{"id":"resp-1","ok":true}"#);
    assert_eq!(harness.queue.len(), 0);
    assert_eq!(harness.binder.calls(), 0);
}

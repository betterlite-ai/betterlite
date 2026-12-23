#[tokio::test]
async fn upstream_text_frames_reach_the_client_unchanged() {
    let harness = Harness::new();
    harness.upstream.push_text("hello");
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.client.sent_text(), vec!["hello".to_owned()]);
}

#[tokio::test]
async fn upstream_binary_frames_reach_the_client_unchanged() {
    let harness = Harness::new();
    harness.upstream.push_binary(b"\x01\x02");
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(
        harness.client.sent_bytes(),
        vec![Bytes::from_static(b"\x01\x02")]
    );
}

#[tokio::test]
async fn upstream_json_object_frames_are_kept_in_order() {
    let harness = Harness::new();
    harness.upstream.push_text(r#"{"first":1}"#);
    harness.upstream.push_text(r#"{"second":2}"#);
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    assert_eq!(
        as_json(&capture.response_body),
        json(r#"[{"first":1},{"second":2}]"#)
    );
}

#[tokio::test]
async fn upstream_frames_that_are_not_objects_are_not_kept() {
    let harness = Harness::new();
    harness.upstream.push_text("[1,2]");
    harness.upstream.push_text("not json");
    harness.upstream.push_text("42");
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(
        harness.client.sent_text(),
        vec!["[1,2]".to_owned(), "not json".to_owned(), "42".to_owned()]
    );
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    assert_eq!(as_json(&capture.response_body), json("[]"));
}

#[tokio::test]
async fn upstream_binary_json_objects_are_kept() {
    let harness = Harness::new();
    harness.upstream.push_binary(br#"{"binary":true}"#);
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    assert_eq!(
        as_json(&capture.response_body),
        json(r#"[{"binary":true}]"#)
    );
}

#[tokio::test]
async fn upstream_client_send_failure_takes_the_unexpected_arm() {
    let harness = Harness::new();
    harness.client.fail_send("client gone");
    harness.upstream.push_text("hello");
    harness.run(&args()).await.unwrap();
    let failure = harness.hooks.failure();
    assert_eq!(cause_text(&failure.cause), "client gone");
    assert_eq!(
        harness.client.closes(),
        vec![(1011, "WebSocket passthrough error".to_owned())]
    );
    assert_eq!(harness.upstream.closes(), 1);
}

#[tokio::test]
async fn upstream_recv_failure_takes_the_unexpected_arm() {
    let harness = Harness::new();
    harness.upstream.push_error("recv failed");
    harness.run(&args()).await.unwrap();
    let failure = harness.hooks.failure();
    assert_eq!(cause_text(&failure.cause), "recv failed");
    assert_eq!(
        harness.client.closes(),
        vec![(1011, "WebSocket passthrough error".to_owned())]
    );
    assert_eq!(harness.upstream.closes(), 1);
}

#[tokio::test]
async fn upstream_recv_failure_skips_the_success_completion() {
    let harness = Harness::new();
    harness.upstream.push_error("recv failed");
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.queue.job_count(), 0);
    assert!(harness.normalizer.captures().is_empty());
}

#[tokio::test]
async fn client_text_frames_reach_the_upstream() {
    let harness = Harness::new();
    harness.client.push_text("hello");
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.upstream.sent_text(), vec!["hello".to_owned()]);
}

#[tokio::test]
async fn client_binary_frames_reach_the_upstream() {
    let harness = Harness::new();
    harness.client.push_binary(b"\x00\x01");
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(
        harness.upstream.sent_bytes(),
        vec![Bytes::from_static(b"\x00\x01")]
    );
}

#[tokio::test]
async fn client_disconnect_closes_the_upstream() {
    let harness = Harness::new();
    harness.client.push_disconnect();
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.upstream.closes(), 1);
    assert!(harness.client.closes().is_empty());
    assert_eq!(harness.queue.job_count(), 1);
}

#[tokio::test]
async fn client_other_frames_are_skipped() {
    let harness = Harness::new();
    harness.client.push_other();
    harness.client.push_text("after");
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.upstream.sent_text(), vec!["after".to_owned()]);
}

#[tokio::test]
async fn client_receive_error_closes_the_upstream_and_succeeds() {
    let harness = Harness::new();
    harness.client.push_error("receive failed");
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.upstream.closes(), 1);
    assert_eq!(harness.client.closes(), vec![(1000, String::new())]);
    assert_eq!(harness.queue.job_count(), 1);
    assert!(!harness.hooks.failure_seen());
}

#[tokio::test]
async fn client_send_error_closes_the_upstream_and_succeeds() {
    let harness = Harness::new();
    harness.upstream.fail_send("send failed");
    harness.client.push_text("hello");
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.upstream.closes(), 1);
    assert_eq!(harness.client.closes(), vec![(1000, String::new())]);
    assert_eq!(harness.queue.job_count(), 1);
    assert!(!harness.hooks.failure_seen());
}

#[tokio::test]
async fn client_setup_data_is_ignored_for_a_plain_endpoint() {
    let harness = Harness::new();
    let frame =
        r#"{"setup":{"model":"projects/p/locations/l/publishers/google/models/gemini-live"}}"#;
    harness.client.push_text(frame);
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.state().model, "unknown");
    assert_eq!(harness.upstream.sent_text(), vec![frame.to_owned()]);
}

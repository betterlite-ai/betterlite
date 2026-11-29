#[tokio::test]
async fn close_an_upstream_error_close_is_relayed() {
    let harness = Harness::new();
    harness
        .upstream
        .push_close(Some(close(4000, "upstream going away")));
    harness.run(&args()).await.unwrap();
    assert_eq!(
        harness.client.closes(),
        vec![(4000, "upstream going away".to_owned())]
    );
}

#[tokio::test]
async fn close_a_plain_1000_close_is_not_relayed() {
    let harness = Harness::new();
    harness.upstream.push_close(Some(close(1000, "")));
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.client.closes(), vec![(1000, String::new())]);
}

#[tokio::test]
async fn close_an_unsendable_code_is_not_relayed() {
    let harness = Harness::new();
    harness.upstream.push_close(Some(close(1005, "no status")));
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.client.closes(), vec![(1000, String::new())]);
}

#[tokio::test]
async fn close_a_long_reason_is_cut_to_the_close_frame_limit() {
    let harness = Harness::new();
    harness
        .upstream
        .push_close(Some(close(4001, &"x".repeat(200))));
    harness.run(&args()).await.unwrap();
    let closes = harness.client.closes();
    assert_eq!(closes.len(), 1);
    assert_eq!(closes[0].0, 4001);
    assert_eq!(closes[0].1.len(), 123);
}

#[tokio::test]
async fn close_a_client_disconnect_relays_nothing() {
    let harness = Harness::new();
    harness.client.push_disconnect();
    harness.upstream.push_close(Some(close(4000, "late")));
    harness.run(&args()).await.unwrap();
    assert!(harness.client.closes().is_empty());
}

#[tokio::test]
async fn close_an_already_closed_client_relays_nothing() {
    let harness = Harness::new();
    harness
        .client
        .set_states(WebSocketState::Disconnected, WebSocketState::Connected);
    harness.upstream.push_close(Some(close(4000, "bye")));
    harness.run(&args()).await.unwrap();
    assert!(harness.client.closes().is_empty());
}

#[tokio::test]
async fn close_an_upstream_close_without_a_frame_relays_nothing() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.client.closes(), vec![(1000, String::new())]);
}

#[tokio::test]
async fn close_the_relayed_close_suppresses_the_final_close() {
    let harness = Harness::new();
    harness.upstream.push_close(Some(close(1001, "going away")));
    harness.run(&args()).await.unwrap();
    assert_eq!(
        harness.client.closes(),
        vec![(1001, "going away".to_owned())]
    );
}

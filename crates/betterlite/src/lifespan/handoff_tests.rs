use super::tests::run_for_handoff;

#[tokio::test]
async fn handoff_run_proxy_serves_between_start_and_stop() {
    let entries = run_for_handoff().await;
    let served = entries
        .iter()
        .position(|entry| entry.starts_with("serve "))
        .unwrap();
    let shutdown = entries
        .iter()
        .position(|entry| entry.starts_with("step PauseScheduledJobs"))
        .unwrap();

    assert!(served < shutdown);
    assert!(
        entries[..served]
            .iter()
            .any(|entry| entry == "jwt_auth memory=60.0 redis=None")
    );
    assert!(
        entries[shutdown..]
            .iter()
            .any(|entry| entry == "flush_langfuse")
    );
}

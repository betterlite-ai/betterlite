use super::tests::{run_for_handoff, run_for_handoff_with_buffer};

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

#[tokio::test]
async fn handoff_installs_shared_cache_targets_before_redis_selection_and_startup_event() {
    let entries = run_for_handoff().await;
    let installed = entries
        .iter()
        .position(|entry| entry == "install_cache_inputs")
        .unwrap();
    let selected = entries
        .iter()
        .position(|entry| entry.starts_with("select_usage_redis"))
        .unwrap();
    let startup_event = entries
        .iter()
        .position(|entry| entry == "startup_event")
        .unwrap();

    assert!(installed < selected);
    assert!(selected < startup_event);
}

#[tokio::test]
async fn handoff_redis_steps_share_the_factory_and_run_startup_event_before_buffer_build() {
    let entries = run_for_handoff_with_buffer().await;
    let selected = entries
        .iter()
        .find(|entry| entry.starts_with("select_usage_redis"))
        .unwrap();
    let buffer_factory = entries
        .iter()
        .find(|entry| entry.starts_with("buffer_factory="))
        .unwrap();
    let startup_event = entries
        .iter()
        .position(|entry| entry == "startup_event")
        .unwrap();
    let buffer_build = entries
        .iter()
        .position(|entry| entry == "build_buffer_redis")
        .unwrap();

    assert_eq!(
        selected.strip_prefix("select_usage_redis factory="),
        buffer_factory.strip_prefix("buffer_factory=")
    );
    assert!(startup_event < buffer_build);
}

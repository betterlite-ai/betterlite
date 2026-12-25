use std::sync::Arc;
use std::time::Duration;

use tokio::time::sleep;

use super::super::auth_pubsub::AuthPubSub;
use super::deployment_support::{SyncHarness, auth_cache, dead_redis, wait_for_log};
use crate::background_jobs::ports::AuthInvalidation as _;
use crate::config_boot::test_support::capture_logs;

#[tokio::test]
async fn start_reaches_deployment_sync_with_redis() {
    let harness = SyncHarness::new();
    let redis = dead_redis().await;
    let cache = Arc::new(auth_cache());
    let additional = vec![Arc::clone(cache.in_memory_cache_for("user-cache"))];
    let (logs, _guard) = capture_logs();
    let port = AuthPubSub::new(
        Arc::clone(&harness.sync),
        Some(redis),
        Arc::clone(&cache),
        additional,
        Vec::new(),
    );
    port.start();
    wait_for_log(&logs, "auth cache invalidation subscriber redis error").await;
    harness.sync.stop_auth_invalidation().await;
}

#[tokio::test]
async fn start_without_redis_spawns_no_subscriber() {
    let harness = SyncHarness::new();
    let cache = Arc::new(auth_cache());
    let (logs, _guard) = capture_logs();
    let port = AuthPubSub::new(
        Arc::clone(&harness.sync),
        None,
        cache,
        Vec::new(),
        Vec::new(),
    );
    port.start();
    sleep(Duration::from_millis(20)).await;
    assert!(
        !logs
            .contents()
            .contains("auth cache invalidation subscriber")
    );
    harness.sync.stop_auth_invalidation().await;
}

use std::sync::Arc;
use std::time::Duration;

use tokio::time::sleep;

use super::super::sync_steps::SyncSteps;
use super::deployment_support::{SyncHarness, dead_redis, wait_for_log};
use super::support::database_handle;
use crate::background_jobs::ports::DeploymentSyncSteps as _;
use crate::config_boot::test_support::capture_logs;

#[tokio::test]
async fn add_deployment_reaches_the_deployment_sync_with_the_database() {
    let harness = SyncHarness::new();
    let steps = SyncSteps::new(Arc::clone(&harness.sync), database_handle(), None);
    steps.add_deployment().await;
    assert_eq!(
        harness.journal.entries().join(","),
        "ui:db,rows:db,credentials:db,objects"
    );
}

#[tokio::test]
async fn start_config_sync_starts_the_subscriber_with_redis() {
    let harness = SyncHarness::new();
    let redis = dead_redis().await;
    let (logs, _guard) = capture_logs();
    let steps = SyncSteps::new(Arc::clone(&harness.sync), database_handle(), Some(redis));
    steps.start_config_sync();
    wait_for_log(&logs, "config sync subscriber redis error").await;
    harness.sync.stop_config_sync().await;
}

#[tokio::test]
async fn start_config_sync_without_redis_spawns_no_subscriber() {
    let harness = SyncHarness::new();
    let (logs, _guard) = capture_logs();
    let steps = SyncSteps::new(Arc::clone(&harness.sync), database_handle(), None);
    steps.start_config_sync();
    sleep(Duration::from_millis(20)).await;
    assert!(!logs.contents().contains("config sync subscriber"));
    harness.sync.stop_config_sync().await;
}

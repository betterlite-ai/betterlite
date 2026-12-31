#![cfg(test)]

use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use betterlite_server_management::model_block::reload::WriteReload as _;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use rstest::rstest;
use tokio::time::Instant;

use super::{RELOAD_DEADLINE, SyncReload};

// counts a reconcile only once the reload polls it; a stalled one never finishes
struct CountingSync {
    calls: AtomicUsize,
    stalls: bool,
}

impl DeploymentSyncPort for CountingSync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.stalls {
                pending::<()>().await;
            }
        })
    }
}

// a model write awaits one reconcile, with or without a serving router, and answers once the deadline passes
#[rstest]
#[case::reconciled(false, Duration::ZERO)]
#[case::stalled(true, RELOAD_DEADLINE)]
#[tokio::test(start_paused = true)]
async fn automatic_router_pipeline_behaviors(#[case] stalls: bool, #[case] waited: Duration) {
    let sync = CountingSync {
        calls: AtomicUsize::new(0),
        stalls,
    };
    let mut reload = SyncReload { sync: &sync };
    let started = Instant::now();
    let outcome = reload.reload_after_write().await;
    let elapsed = started.elapsed();
    assert_eq!(sync.calls.load(Ordering::SeqCst), 1);
    assert!(elapsed >= waited);
    assert!(elapsed < waited.saturating_add(Duration::from_secs(1)));
    assert!(outcome.still_desired.is_none());
    assert!(outcome.live_after.is_none());
}

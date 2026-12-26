use std::sync::Arc;

use tokio::sync::Mutex as AsyncMutex;

use crate::deployment_sync::ports::LiveCleanupScheduler;
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::tests::handoff_support::{
    Extra, HandoffSetup, PLAIN, registered_jobs, start_handoff,
};

#[tokio::test]
async fn slot_holds_the_kept_scheduler() {
    let with_jobs = HandoffSetup {
        extras: &[Extra::Database, Extra::Jobs],
        ..PLAIN
    };
    let handoff = start_handoff(with_jobs).await;
    let started = handoff.started();
    let kept = started
        .stop
        .scheduler
        .as_ref()
        .expect("start keeps the registered scheduler");
    let slot = started
        .cleanup_scheduler
        .get()
        .expect("start sets the cleanup slot");
    let kept_live: LiveCleanupScheduler = Arc::<AsyncMutex<ProxyScheduler>>::clone(kept);
    assert!(Arc::ptr_eq(slot, &kept_live));
    let Err(_refused) = started.cleanup_scheduler.set(kept_live) else {
        panic!("the slot is set only once");
    };
    let recorded = started.config_sync.overlay.lock().await.cleanup.clone();
    assert_eq!(recorded, registered_jobs().cleanup);
    handoff.stop().await;
}

#[tokio::test]
async fn no_jobs_leave_the_slot_empty() {
    let handoff = start_handoff(HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    })
    .await;
    let started = handoff.started();
    assert!(started.stop.scheduler.is_none());
    assert!(started.cleanup_scheduler.get().is_none());
    handoff.stop().await;
}

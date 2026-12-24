#![cfg(test)]

use std::sync::Arc;

use crate::lifespan::tests::handoff_support::{PLAIN, address, start_handoff};

#[tokio::test]
async fn handoff_spend_runtime_fills_the_startup_slot() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    assert_eq!(
        handoff.pointer("spend_runtime"),
        address(&started.spend_runtime)
    );
    let runtime = started
        .spend_runtime
        .get()
        .expect("start installs the spend runtime");
    assert!(Arc::ptr_eq(
        &runtime.leases,
        &started.model_sync.spend_leases.manager
    ));
    assert!(runtime.spend_logs.is_none());
    assert!(runtime.flush.lock().unwrap().is_none());
    handoff.stop().await;
}

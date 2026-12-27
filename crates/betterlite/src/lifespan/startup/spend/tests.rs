#![cfg(test)]

use std::sync::Arc;

use crate::db_config_overlay::tracebacks::TRACEBACKS_VARIABLE;
use crate::lifespan::tests::handoff_support::{HandoffSetup, PLAIN, address, start_handoff};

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

// the overlay reload sends on the channel the install sent the startup value into, so the runtime's receiver follows it
#[tokio::test]
async fn handoff_spend_tracebacks_share_one_sender() {
    let suppressed = HandoffSetup {
        environment: &[(TRACEBACKS_VARIABLE, "true")],
        ..PLAIN
    };
    let handoff = start_handoff(suppressed).await;
    let started = handoff.started();
    let runtime = started
        .spend_runtime
        .get()
        .expect("start installs the spend runtime");
    let mut tracebacks = runtime.tracebacks.clone();
    assert!(tracebacks.borrow_and_update().suppress);
    let mut live = started.environment.lock().await;
    live.insert(TRACEBACKS_VARIABLE.to_owned(), "false".to_owned());
    drop(live);
    started
        .config_sync
        .shared
        .config_overlay
        .reload_config()
        .await
        .unwrap();
    assert!(tracebacks.has_changed().unwrap());
    assert!(!tracebacks.borrow_and_update().suppress);
    handoff.stop().await;
}

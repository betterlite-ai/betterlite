use crate::lifespan::tests::handoff_support::{
    Extra, HandoffSetup, PLAIN, address, count, start_handoff,
};

const ROI_STEP: &str = "step RoiScheduledSync";

#[tokio::test]
async fn roi_step_gets_the_started_slot() {
    let handoff = start_handoff(HandoffSetup {
        extras: &[Extra::Database, Extra::Jobs],
        ..PLAIN
    })
    .await;
    assert_eq!(count(&handoff.entries(), ROI_STEP), 1);
    let started = handoff.started();
    assert_eq!(
        handoff.pointer("roi_scheduled_sync roi"),
        address(&started.roi)
    );
    let outputs = started.outputs();
    assert_eq!(address(&outputs.roi), address(&started.roi));
    assert!(started.roi.get().is_none());
    handoff.stop().await;
}

#[tokio::test]
async fn no_scheduler_skips_roi_step() {
    let handoff = start_handoff(HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    })
    .await;
    assert_eq!(count(&handoff.entries(), ROI_STEP), 0);
    handoff.stop().await;
}

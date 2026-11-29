#![cfg(test)]

use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use tokio_util::task::TaskTracker;

use crate::key_events::types::{KeyEventCaller, RotatedEvent};
use crate::key_rotation_write::effects::{
    RotatedDelivery, RotationEvents, SupervisedRotationEvents,
};

use super::*;

#[derive(Default)]
struct RecordedDelivery {
    delivered: Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl RotatedDelivery for RecordedDelivery {
    async fn deliver(
        self: Arc<Self>,
        _event: RotatedEvent,
        _caller: KeyEventCaller,
        changed_by: Option<String>,
    ) {
        tokio::task::yield_now().await;
        self.delivered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(changed_by);
    }
}

#[tokio::test]
async fn supervised_events_deliver_inside_the_tracker() {
    let recorder = Recorder::default();
    Run::new()
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    let delivery: Arc<RecordedDelivery> = Arc::default();
    let tracker = TaskTracker::new();
    let deliverer: Arc<dyn RotatedDelivery> = Arc::clone(&delivery);
    let events = SupervisedRotationEvents {
        tasks: &tracker,
        delivery: deliverer,
    };
    events.schedule_rotated(
        recorder.rotated_event(),
        KeyEventCaller::default(),
        Some(CHANGED_BY),
    );
    tracker.close();
    tracker.wait().await;
    let delivered = delivery
        .delivered
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(delivered, vec![Some(String::from(CHANGED_BY))]);
}

#[tokio::test]
async fn response_then_event() {
    let mut row = BTreeMap::new();
    row.insert(
        String::from("token"),
        JsonData::String(String::from("stored-hash")),
    );
    row.insert(
        String::from("router_settings"),
        JsonData::String(String::from("not json")),
    );
    let mut invalid_recorder = Recorder::default();
    invalid_recorder.update = TokenUpdate::Fixed(row);
    let error = Run::new()
        .run(&invalid_recorder)
        .await
        .err()
        .expect("an invalid stored column fails the response");
    assert!(matches!(error, RotationError::Decode(_)));
    assert!(
        ran(&invalid_recorder, "sync_groups"),
        "the credential swaps finish before the response is validated"
    );
    assert!(
        !ran(&invalid_recorder, "queue_rotated"),
        "the rotated event is queued only after the response validates"
    );

    let success_recorder = Recorder::default();
    let response = Run::new()
        .run(&success_recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(success_recorder.names().last(), Some(&"queue_rotated"));
    assert_eq!(
        find_queue(&success_recorder).key,
        raw_response_key(&response)
    );
}

#[tokio::test]
async fn event_carries_changed_by() {
    let bodyless_recorder = Recorder::default();
    Run::new()
        .run(&bodyless_recorder)
        .await
        .expect("the rotation succeeds");
    let queue = find_queue(&bodyless_recorder);
    assert_eq!(queue.changed_by, Some(String::from(CHANGED_BY)));
    assert!(!queue.has_data);

    let body_recorder = Recorder::default();
    Run::new()
        .with_data(json!({"metadata": {"tier": "gold"}}))
        .run(&body_recorder)
        .await
        .expect("the rotation succeeds");
    assert!(find_queue(&body_recorder).has_data);

    let anonymous_recorder = Recorder::default();
    let mut run = Run::new();
    run.changed_by = None;
    run.run(&anonymous_recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(find_queue(&anonymous_recorder).changed_by, None);
}

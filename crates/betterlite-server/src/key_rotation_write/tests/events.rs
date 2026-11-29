#![cfg(test)]

use super::*;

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
    let mut recorder = Recorder::default();
    recorder.update = TokenUpdate::Fixed(row);
    let error = Run::new()
        .run(&recorder)
        .await
        .err()
        .expect("an invalid stored column fails the response");
    assert!(matches!(error, RotationError::Decode(_)));
    assert!(
        ran(&recorder, "sync_groups"),
        "the credential swaps finish before the response is validated"
    );
    assert!(
        !ran(&recorder, "queue_rotated"),
        "the rotated event is queued only after the response validates"
    );

    let recorder = Recorder::default();
    let response = Run::new()
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(recorder.names().last(), Some(&"queue_rotated"));
    assert_eq!(find_queue(&recorder).2, raw_response_key(&response));
}

#[tokio::test]
async fn event_carries_changed_by() {
    let recorder = Recorder::default();
    Run::new()
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    let (changed_by, has_data, _) = find_queue(&recorder);
    assert_eq!(changed_by, Some(String::from(CHANGED_BY)));
    assert!(!has_data);

    let recorder = Recorder::default();
    Run::new()
        .with_data(json!({"metadata": {"tier": "gold"}}))
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert!(find_queue(&recorder).1);

    let recorder = Recorder::default();
    let mut run = Run::new();
    run.changed_by = None;
    run.run(&recorder).await.expect("the rotation succeeds");
    assert_eq!(find_queue(&recorder).0, None);
}

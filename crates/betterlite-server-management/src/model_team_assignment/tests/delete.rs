#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::timeout;

use super::super::delete::{CONFIG_OBJECT_TYPE, delete_team_models};
use super::super::error::ModelTeamAssignmentError;
use super::super::types::DeleteEffects;
use super::support::{Evicted, FakeDeletion, FakeEviction, FakePublisher};
use crate::model_reconcile_lock::ModelReconcileLock;

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn expected(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn deleting(values: &[&str]) -> FakeDeletion {
    FakeDeletion {
        ids: ids(values),
        fail: false,
        team_ids: Mutex::new(Vec::new()),
    }
}

#[tokio::test]
async fn deletions_publish_then_evict() {
    let deletion = deleting(&["model-1", "model-2"]);
    let publisher = FakePublisher::default();
    let lock = ModelReconcileLock::default();
    let eviction = FakeEviction::new(&lock);
    let effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        eviction: &eviction,
    };
    let deleted = delete_team_models(&ids(&["team-1"]), &effects)
        .await
        .expect("the delete runs");
    assert_eq!(deleted, ids(&["model-1", "model-2"]));
    assert_eq!(
        *deletion.team_ids.lock().expect("the calls open"),
        vec![ids(&["team-1"])]
    );
    assert_eq!(publisher.published(), vec![CONFIG_OBJECT_TYPE.to_owned()]);
}

#[tokio::test]
async fn delete_team_models_evicts_catalog_then_router() {
    let deletion = deleting(&["model-2", "model-1"]);
    let publisher = FakePublisher::default();
    let lock = ModelReconcileLock::default();
    let eviction = FakeEviction::new(&lock);
    let effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        eviction: &eviction,
    };
    delete_team_models(&ids(&["team-1"]), &effects)
        .await
        .expect("the delete runs");
    assert_eq!(
        eviction.calls(),
        vec![
            (Evicted::Catalog(expected(&["model-1", "model-2"])), true),
            (Evicted::Router(String::from("model-2")), true),
            (Evicted::Router(String::from("model-1")), true),
        ]
    );
    assert!(lock.try_lock().is_ok(), "the lock is released afterwards");
}

#[tokio::test]
async fn delete_team_models_without_rows_evicts_no_deployment() {
    let deletion = FakeDeletion::default();
    let publisher = FakePublisher::default();
    let lock = ModelReconcileLock::default();
    let eviction = FakeEviction::new(&lock);
    let effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        eviction: &eviction,
    };
    let deleted = delete_team_models(&ids(&["team-1"]), &effects)
        .await
        .expect("the delete runs");
    assert!(deleted.is_empty());
    assert!(publisher.published().is_empty());
    assert_eq!(
        eviction.calls(),
        vec![(Evicted::Catalog(BTreeSet::new()), true)]
    );
}

#[tokio::test]
async fn a_publish_failure_stops_local_removal() {
    let deletion = deleting(&["model-1"]);
    let publisher = FakePublisher::failing();
    let lock = ModelReconcileLock::default();
    let eviction = FakeEviction::new(&lock);
    let effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        eviction: &eviction,
    };
    let error = delete_team_models(&ids(&["team-1"]), &effects)
        .await
        .expect_err("the publish fails");
    assert!(matches!(error, ModelTeamAssignmentError::Failure { .. }));
    assert!(eviction.calls().is_empty());
}

#[tokio::test]
async fn a_delete_failure_stops_everything() {
    let deletion = FakeDeletion {
        ids: Vec::new(),
        fail: true,
        team_ids: Mutex::new(Vec::new()),
    };
    let publisher = FakePublisher::default();
    let lock = ModelReconcileLock::default();
    let eviction = FakeEviction::new(&lock);
    let effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        eviction: &eviction,
    };
    delete_team_models(&ids(&["team-1"]), &effects)
        .await
        .expect_err("the transaction rolls back");
    assert!(publisher.published().is_empty());
    assert!(eviction.calls().is_empty());
}

#[tokio::test]
async fn the_reconcile_lock_precedes_removal() {
    let lock = ModelReconcileLock::default();
    let held = lock.clone();
    let guard = held.lock().await;
    let deletion = deleting(&["model-1"]);
    let publisher = FakePublisher::default();
    let eviction = FakeEviction::new(&lock);
    let effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        eviction: &eviction,
    };
    let team_ids = ids(&["team-1"]);
    let mut future = Box::pin(delete_team_models(&team_ids, &effects));
    assert!(
        timeout(Duration::from_millis(100), &mut future)
            .await
            .is_err(),
        "the delete waits for the reconcile lock"
    );
    assert_eq!(publisher.published(), vec![CONFIG_OBJECT_TYPE.to_owned()]);
    assert!(eviction.calls().is_empty());
    drop(guard);
    let deleted = future.await.expect("the delete finishes");
    assert_eq!(deleted, ids(&["model-1"]));
    assert_eq!(
        eviction.calls(),
        vec![
            (Evicted::Catalog(expected(&["model-1"])), true),
            (Evicted::Router(String::from("model-1")), true),
        ]
    );
}

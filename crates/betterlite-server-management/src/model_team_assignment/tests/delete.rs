#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::timeout;

use super::super::delete::{CONFIG_OBJECT_TYPE, delete_team_models};
use super::super::error::ModelTeamAssignmentError;
use super::super::types::DeleteEffects;
use super::support::{FakeCatalog, FakeDeletion, FakePublisher, FakeRouter};
use crate::model_reconcile_lock::ModelReconcileLock;

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn expected(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[tokio::test]
async fn deletions_publish_then_evict() {
    let deletion = FakeDeletion {
        ids: ids(&["model-1", "model-2"]),
        fail: false,
        team_ids: Mutex::new(Vec::new()),
    };
    let publisher = FakePublisher::default();
    let lock = ModelReconcileLock::default();
    let mut catalog = FakeCatalog::default();
    let removals = catalog.shared();
    let mut router = FakeRouter::default();
    let seen = router.shared();
    let mut effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        catalog: &mut catalog,
        router: Some(&mut router),
    };
    let deleted = delete_team_models(&ids(&["team-1"]), &mut effects)
        .await
        .expect("the delete runs");
    assert_eq!(deleted, ids(&["model-1", "model-2"]));
    assert_eq!(
        *deletion.team_ids.lock().expect("the calls open"),
        vec![ids(&["team-1"])]
    );
    assert_eq!(publisher.published(), vec![CONFIG_OBJECT_TYPE.to_owned()]);
    let recorded = removals.lock().expect("the removals open");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0], expected(&["model-1", "model-2"]));
    assert_eq!(
        *seen.lock().expect("the deletions open"),
        ids(&["model-1", "model-2"])
    );
}

#[tokio::test]
async fn an_empty_delete_does_not_publish() {
    let deletion = FakeDeletion::default();
    let publisher = FakePublisher::default();
    let lock = ModelReconcileLock::default();
    let mut catalog = FakeCatalog::default();
    let removals = catalog.shared();
    let mut effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        catalog: &mut catalog,
        router: None,
    };
    let deleted = delete_team_models(&ids(&["team-1"]), &mut effects)
        .await
        .expect("the delete runs");
    assert!(deleted.is_empty());
    assert!(publisher.published().is_empty());
    let recorded = removals.lock().expect("the removals open");
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].is_empty());
    drop(recorded);
}

#[tokio::test]
async fn a_publish_failure_stops_local_removal() {
    let deletion = FakeDeletion {
        ids: ids(&["model-1"]),
        fail: false,
        team_ids: Mutex::new(Vec::new()),
    };
    let publisher = FakePublisher::failing();
    let lock = ModelReconcileLock::default();
    let mut catalog = FakeCatalog::default();
    let removed = catalog.shared();
    let mut router = FakeRouter::default();
    let seen = router.shared();
    let mut effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        catalog: &mut catalog,
        router: Some(&mut router),
    };
    let error = delete_team_models(&ids(&["team-1"]), &mut effects)
        .await
        .expect_err("the publish fails");
    assert!(matches!(error, ModelTeamAssignmentError::Failure { .. }));
    assert!(removed.lock().expect("the removals open").is_empty());
    assert!(seen.lock().expect("the deletions open").is_empty());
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
    let mut catalog = FakeCatalog::default();
    let removed = catalog.shared();
    let mut effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        catalog: &mut catalog,
        router: None,
    };
    delete_team_models(&ids(&["team-1"]), &mut effects)
        .await
        .expect_err("the transaction rolls back");
    assert!(publisher.published().is_empty());
    assert!(removed.lock().expect("the removals open").is_empty());
}

#[tokio::test]
async fn the_reconcile_lock_precedes_removal() {
    let lock = ModelReconcileLock::default();
    let held = lock.clone();
    let guard = held.lock().await;
    let deletion = FakeDeletion {
        ids: ids(&["model-1"]),
        fail: false,
        team_ids: Mutex::new(Vec::new()),
    };
    let publisher = FakePublisher::default();
    let mut catalog = FakeCatalog::default();
    let removed = catalog.shared();
    let mut router = FakeRouter::default();
    let seen = router.shared();
    let mut effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        catalog: &mut catalog,
        router: Some(&mut router),
    };
    let team_ids = ids(&["team-1"]);
    let mut future = Box::pin(delete_team_models(&team_ids, &mut effects));
    assert!(
        timeout(Duration::from_millis(100), &mut future)
            .await
            .is_err(),
        "the delete waits for the reconcile lock"
    );
    assert_eq!(publisher.published(), vec![CONFIG_OBJECT_TYPE.to_owned()]);
    assert!(removed.lock().expect("the removals open").is_empty());
    assert!(seen.lock().expect("the deletions open").is_empty());
    drop(guard);
    let deleted = future.await.expect("the delete finishes");
    assert_eq!(deleted, ids(&["model-1"]));
    assert_eq!(
        removed.lock().expect("the removals open")[0],
        expected(&["model-1"])
    );
    assert_eq!(*seen.lock().expect("the deletions open"), ids(&["model-1"]));
}

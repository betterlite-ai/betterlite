#![cfg(test)]

use std::error::Error as _;
use std::future::pending;
use std::time::Duration;
use tokio::time::{Instant, advance, error::Elapsed, sleep};

use super::{Operation, RotationStorage, bounded};
use crate::startup_checks::database_steps::tests::ConfigDatabase;
use betterlite_db::database_reencryption::storage::SecretStorage as _;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc::channel;

#[tokio::test(start_paused = true)]
async fn rotation_deadline_resets_between_operations_and_keeps_the_cause() {
    bounded(Operation::Read, sleep(Duration::from_secs(8)))
        .await
        .unwrap();
    advance(Duration::from_secs(30)).await;
    bounded(Operation::Write, sleep(Duration::from_secs(8)))
        .await
        .unwrap();
    let started = Instant::now();
    let error = bounded(Operation::Write, pending::<()>())
        .await
        .unwrap_err();
    assert!(matches!(error.operation, Operation::Write));
    assert!(error.source().unwrap().downcast_ref::<Elapsed>().is_some());
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    let read = bounded(Operation::Read, pending::<()>()).await.unwrap_err();
    assert!(matches!(read.operation, Operation::Read));
}

#[tokio::test]
async fn rotation_restores_the_session_timeout_between_storage_operations() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let client = database.handle.store.session().await.unwrap();
    client
        .batch_execute("SET statement_timeout = '31s'")
        .await
        .unwrap();
    let (deadlines, _receiver) = channel(1);
    let storage = RotationStorage {
        client: &client,
        expired: AtomicBool::new(false),
        deadlines,
    };
    storage.secret_columns().await.unwrap();
    let restored: String = client
        .query_one("SHOW statement_timeout", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(restored, "31s");
    drop(client);
    database.close().await;
}

#![cfg(test)]

use std::future::pending;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use betterlite_db::database_reencryption::MigrationError;
use tokio::time::{Instant, advance, pause, resume, sleep};

use super::RotationStorage;
use crate::startup_checks::database_steps::tests::ConfigDatabase;

#[tokio::test]
async fn rotation_deadline_resets_between_operations_and_keeps_the_cause() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let client = database.handle.store.session().await.unwrap();
    let storage = RotationStorage {
        client: &client,
        expired: AtomicBool::new(false),
    };
    pause();
    let read = async {
        sleep(Duration::from_secs(8)).await;
        Ok(42_i32)
    };
    assert_eq!(
        storage.bounded(read, MigrationError::Read).await.unwrap(),
        42_i32
    );
    advance(Duration::from_secs(30)).await;
    let write = async {
        sleep(Duration::from_secs(8)).await;
        Ok(true)
    };
    assert!(storage.bounded(write, MigrationError::Write).await.unwrap());
    assert!(!storage.expired.load(Ordering::Relaxed));
    let started = Instant::now();
    let error = storage
        .bounded::<(), _>(pending(), MigrationError::Write)
        .await
        .unwrap_err();
    let MigrationError::Write(driver) = error else {
        panic!("expected a timed-out write");
    };
    assert!(driver.to_string().contains("timeout"));
    assert!(storage.expired.load(Ordering::Relaxed));
    assert!(started.elapsed() >= Duration::from_secs(10));
    resume();
    drop(client);
    database.close().await;
}

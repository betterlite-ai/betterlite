#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rstest::rstest;
use tokio::task::yield_now;
use tokio::time::advance;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::spawn_interval_job;

fn runs(calls: &Mutex<usize>) -> usize {
    *calls.lock().unwrap_or_else(PoisonError::into_inner)
}

#[tokio::test(start_paused = true)]
async fn interval_job_runs_after_one_period_and_stops_on_shutdown() {
    let calls = Arc::new(Mutex::new(0_usize));
    let counter = Arc::clone(&calls);
    let tasks = TaskTracker::new();
    let shutdown = CancellationToken::new();
    let handle = spawn_interval_job(
        move || {
            let task_counter = Arc::clone(&counter);
            async move {
                *task_counter.lock().unwrap_or_else(PoisonError::into_inner) += 1;
            }
        },
        60,
        &tasks,
        &shutdown,
    )
    .expect("a positive interval spawns the job");
    advance(Duration::from_secs(59)).await;
    assert_eq!(runs(&calls), 0);
    advance(Duration::from_secs(1)).await;
    yield_now().await;
    assert_eq!(runs(&calls), 1);
    shutdown.cancel();
    tasks.close();
    tasks.wait().await;
    advance(Duration::from_secs(600)).await;
    yield_now().await;
    assert_eq!(runs(&calls), 1);
    handle.await.expect("the interval task ends cleanly");
}

// the guard is a positive interval: zero and a negative one schedule no task
#[rstest]
#[case::zero(0)]
#[case::negative(-5)]
#[tokio::test]
async fn interval_job_without_a_positive_interval_spawns_nothing(#[case] seconds: i64) {
    let tasks = TaskTracker::new();
    let shutdown = CancellationToken::new();
    let spawned = spawn_interval_job(|| async {}, seconds, &tasks, &shutdown);
    assert!(
        spawned.is_none(),
        "a non-positive interval schedules nothing"
    );
    assert!(tasks.is_empty());
}

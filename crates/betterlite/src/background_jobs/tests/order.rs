use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_config::sections::settings::JsonValue;

use crate::background_jobs::ports::WorkerHeartbeat;
use crate::background_jobs::{PROXY_WORKER_HEARTBEAT_JOB_ID, register_background_jobs};
use crate::cleanup_schedule::SPEND_LOG_CLEANUP_JOB_ID;
use crate::job_scheduler::SchedulerState;

use super::support::{
    FixedRng, assert_before, capture_logs, harness, harness_with, period, registered,
};

#[tokio::test(start_paused = true)]
async fn the_cleanup_job_registers_before_the_listener_and_the_start() {
    let harness = harness_with(&[(
        "maximum_spend_logs_retention_period",
        JsonValue::from("30d"),
    )]);
    let (logs, _guard) = capture_logs();
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(SPEND_LOG_CLEANUP_JOB_ID).is_some());
    assert_eq!(Some(86_400), period(&scheduler, SPEND_LOG_CLEANUP_JOB_ID));
    assert_before(&harness.events, "insert:spend_log_cleanup_job", "listener");
    assert_before(&harness.events, "listener", "start");
    let events = harness.events.events();
    assert_eq!(Some("start"), events.last().map(String::as_str));
    assert!(logs.contents().contains(
        "APScheduler started with memory leak prevention settings: removed jitter, increased intervals, misfire_grace_time=3600"
    ));
}

#[tokio::test(start_paused = true)]
async fn no_cleanup_job_registers_without_a_retention_setting() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    assert_eq!(
        None,
        harness.events.position("insert:spend_log_cleanup_job")
    );
    assert!(scheduler.inner.get_job(SPEND_LOG_CLEANUP_JOB_ID).is_none());
    assert!(harness.events.position("start").is_some());
}

#[tokio::test(start_paused = true)]
async fn stagger_offsets_apply_before_the_scheduler_starts() {
    let mut harness = harness();
    harness
        .stagger
        .offsets
        .insert("reset_budget_job".to_owned(), 42);
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.modified.contains(&"reset_budget_job".to_owned()));
    assert_before(&harness.events, "listener", "modify:reset_budget_job");
    assert_before(&harness.events, "modify:reset_budget_job", "start");
}

#[tokio::test(start_paused = true)]
async fn a_disabled_stagger_leaves_the_triggers_alone() {
    let mut harness = harness();
    harness.stagger.enabled = false;
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.modified.is_empty());
    assert!(harness.events.position("start").is_some());
}

#[tokio::test(start_paused = true)]
async fn register_background_jobs_returns_a_running_scheduler_and_the_heartbeat() {
    let harness = harness();
    let inputs = harness.inputs();
    let mut rng = FixedRng(0);
    let mut jobs = register_background_jobs(inputs, &mut rng).await.unwrap();
    assert_eq!(SchedulerState::Running, jobs.scheduler.state());
    assert!(
        jobs.scheduler
            .get_job(PROXY_WORKER_HEARTBEAT_JOB_ID)
            .is_some()
    );
    let heartbeat = Arc::clone(&harness.heartbeat);
    let expected: Arc<dyn WorkerHeartbeat> = heartbeat;
    assert!(Arc::ptr_eq(&jobs.heartbeat, &expected));
    assert_eq!(1, harness.heartbeat.beats.load(Ordering::SeqCst));
    jobs.scheduler.shutdown();
    assert_eq!(SchedulerState::Stopped, jobs.scheduler.state());
}

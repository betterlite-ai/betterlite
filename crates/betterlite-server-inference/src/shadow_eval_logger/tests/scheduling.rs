#![cfg(test)]

use std::sync::Arc;

use betterlite_db::shadow_tables::rows::FunnelStage;

use super::support::{
    Fixture, PanicEvaluation, job, loaded, log_success, payload, request_metadata,
};
use crate::shadow_eval_job_loading::jobs::ActiveShadowEvalJob;
use crate::shadow_eval_logger::logger::MAX_CONCURRENT_SHADOW_TASKS;

// the cap is 16, so one pipeline short of it is 15
const ONE_BELOW_CAP: usize = 15;

fn with_jobs(jobs: Vec<ActiveShadowEvalJob>) -> Fixture {
    let fixture = Fixture::new();
    fixture.jobs.set(loaded(("key", "key-hash"), jobs));
    fixture
}

#[tokio::test]
async fn a_full_in_flight_window_sheds_the_sample_and_counts_it() {
    let fixture = with_jobs(vec![job("job-1", &["a"])]);
    fixture.logger.admission.lock().unwrap().in_flight = MAX_CONCURRENT_SHADOW_TASKS;
    log_success(&fixture, payload(), request_metadata()).await;
    fixture.finish().await;
    assert_eq!(
        fixture.funnel.events(),
        vec![("job-1".to_owned(), FunnelStage::Shed)]
    );
    assert!(fixture.evaluation.calls().is_empty());
    let state = fixture.logger.admission.lock().unwrap();
    assert_eq!(state.in_flight, MAX_CONCURRENT_SHADOW_TASKS);
    assert_eq!(state.job_starts.get("job-1"), None);
}

#[tokio::test]
async fn one_start_counts_every_arm_against_the_turn_budget() {
    let fixture = with_jobs(vec![job("job-1", &["a", "b", "c"])]);
    log_success(&fixture, payload(), request_metadata()).await;
    fixture.finish().await;
    assert_eq!(fixture.evaluation.calls().len(), 1);
    let state = fixture.logger.admission.lock().unwrap();
    assert_eq!(state.job_starts.get("job-1"), Some(&3));
    assert_eq!(state.in_flight, 0);
}

#[tokio::test]
async fn the_cap_is_checked_per_job_within_one_request() {
    let fixture = with_jobs(vec![job("first", &["a"]), job("second", &["a"])]);
    let gate = fixture.evaluation.gate();
    let mut started = fixture.evaluation.signal();
    fixture.logger.admission.lock().unwrap().in_flight = ONE_BELOW_CAP;
    log_success(&fixture, payload(), request_metadata()).await;
    assert!(started.recv().await.is_some());
    assert_eq!(
        fixture.logger.admission.lock().unwrap().in_flight,
        MAX_CONCURRENT_SHADOW_TASKS
    );
    assert_eq!(
        fixture.funnel.events(),
        vec![("second".to_owned(), FunnelStage::Shed)]
    );
    gate.notify_one();
    fixture.finish().await;
    assert_eq!(
        fixture.logger.admission.lock().unwrap().in_flight,
        ONE_BELOW_CAP
    );
}

#[tokio::test]
async fn the_slot_is_released_when_the_pipeline_ends() {
    let fixture = with_jobs(vec![job("job-1", &["a"])]);
    let gate = fixture.evaluation.gate();
    let mut started = fixture.evaluation.signal();
    log_success(&fixture, payload(), request_metadata()).await;
    assert!(started.recv().await.is_some());
    assert_eq!(fixture.logger.admission.lock().unwrap().in_flight, 1);
    gate.notify_one();
    fixture.finish().await;
    assert_eq!(fixture.logger.admission.lock().unwrap().in_flight, 0);
}

#[tokio::test]
async fn the_slot_is_released_when_the_pipeline_panics() {
    let fixture = Fixture::with_pipeline(Arc::new(PanicEvaluation));
    fixture
        .jobs
        .set(loaded(("key", "key-hash"), vec![job("job-1", &["a"])]));
    log_success(&fixture, payload(), request_metadata()).await;
    fixture.finish().await;
    let state = fixture.logger.admission.lock().unwrap();
    assert_eq!(state.in_flight, 0);
    assert_eq!(state.job_starts.get("job-1"), Some(&1));
}

#[tokio::test]
async fn starts_accumulate_across_requests() {
    let fixture = with_jobs(vec![job("job-1", &["a", "b"])]);
    log_success(&fixture, payload(), request_metadata()).await;
    log_success(&fixture, payload(), request_metadata()).await;
    fixture.finish().await;
    let state = fixture.logger.admission.lock().unwrap();
    assert_eq!(state.job_starts.get("job-1"), Some(&4));
    assert_eq!(state.in_flight, 0);
}

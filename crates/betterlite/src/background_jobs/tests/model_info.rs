use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::model_info::ModelInfoRefreshInputs;
use crate::background_jobs::{
    MODEL_INFO_REFRESH_JOB_ID, ModelInfoRefresh, register_model_info_refresh,
};
use crate::job_scheduler::{Clock, ProxyScheduler, SchedulerState};
use crate::scheduled_job_stagger::NextRunTime;

use super::support::{FixedClock, Harness, harness, harness_with, noop_job, origin};

fn inputs(harness: &Harness) -> ModelInfoRefreshInputs {
    let clock: Arc<dyn Clock> = Arc::<FixedClock>::clone(&harness.clock);
    ModelInfoRefreshInputs {
        clock,
        defaults: harness.defaults,
        general_settings: harness.settings.clone(),
        refresh: noop_job(),
    }
}

fn proxy(harness: &Harness) -> ProxyScheduler {
    let clock: Arc<dyn Clock> = Arc::<FixedClock>::clone(&harness.clock);
    ProxyScheduler::new(harness.defaults, clock)
}

#[tokio::test(start_paused = true)]
async fn model_info_refresh_uses_the_proxy_scheduler_when_given() {
    let harness = harness();
    let mut scheduler = proxy(&harness);
    let handle = register_model_info_refresh(Some(&mut scheduler), inputs(&harness)).unwrap();
    assert!(matches!(handle, ModelInfoRefresh::Proxy));
    let job = scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).unwrap();
    assert_eq!(Some(300), job.period_seconds);
    assert_eq!(NextRunTime::Explicit(Some(origin())), job.next_run_time);
    assert_eq!(Some(origin()), job.scheduled_for);
    assert_eq!(SchedulerState::Stopped, scheduler.state());
}

#[tokio::test(start_paused = true)]
async fn model_info_refresh_runs_on_a_private_scheduler_without_one() {
    let harness = harness();
    let mut handle = register_model_info_refresh(None, inputs(&harness)).unwrap();
    {
        let ModelInfoRefresh::Private(private) = &mut handle else {
            panic!("expected a private scheduler");
        };
        assert_eq!(SchedulerState::Running, private.state());
        assert!(private.get_job(MODEL_INFO_REFRESH_JOB_ID).is_some());
    };
    handle.shutdown(None).unwrap();
    let ModelInfoRefresh::Private(private) = &handle else {
        panic!("expected a private scheduler");
    };
    assert_eq!(SchedulerState::Stopped, private.state());
}

#[tokio::test(start_paused = true)]
async fn model_info_refresh_shutdown_removes_the_job_from_the_proxy_scheduler() {
    let harness = harness();
    let mut scheduler = proxy(&harness);
    let mut handle = register_model_info_refresh(Some(&mut scheduler), inputs(&harness)).unwrap();
    scheduler.start();
    handle.shutdown(Some(&mut scheduler)).unwrap();
    assert!(matches!(handle, ModelInfoRefresh::Proxy));
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_none());
    assert_eq!(SchedulerState::Running, scheduler.state());
    scheduler.shutdown();
}

#[tokio::test(start_paused = true)]
async fn model_info_refresh_shutdown_leaves_an_already_removed_job_alone() {
    let harness = harness();
    let mut scheduler = proxy(&harness);
    let mut handle = register_model_info_refresh(Some(&mut scheduler), inputs(&harness)).unwrap();
    scheduler.start();
    handle.shutdown(Some(&mut scheduler)).unwrap();
    handle.shutdown(Some(&mut scheduler)).unwrap();
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_none());
    assert_eq!(SchedulerState::Running, scheduler.state());
    scheduler.shutdown();
}

#[tokio::test(start_paused = true)]
async fn model_info_refresh_is_skipped_when_the_setting_is_exactly_true() {
    let harness = harness_with(&[("disable_model_info_refresh", JsonValue::from(true))]);
    let mut scheduler = proxy(&harness);
    let handle = register_model_info_refresh(Some(&mut scheduler), inputs(&harness)).unwrap();
    assert!(matches!(handle, ModelInfoRefresh::Disabled));
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_none());
}

#[tokio::test(start_paused = true)]
async fn model_info_refresh_is_kept_when_the_setting_is_false() {
    let harness = harness_with(&[("disable_model_info_refresh", JsonValue::from(false))]);
    let mut scheduler = proxy(&harness);
    let handle = register_model_info_refresh(Some(&mut scheduler), inputs(&harness)).unwrap();
    assert!(matches!(handle, ModelInfoRefresh::Proxy));
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_some());
}

#[tokio::test(start_paused = true)]
async fn model_info_refresh_rejects_a_wrong_typed_setting() {
    let harness = harness_with(&[("disable_model_info_refresh", JsonValue::from("true"))]);
    let mut scheduler = proxy(&harness);
    let error = register_model_info_refresh(Some(&mut scheduler), inputs(&harness)).err();
    let Some(BackgroundJobError::InvalidSetting { name }) = error else {
        panic!("expected an invalid setting error");
    };
    assert_eq!("disable_model_info_refresh", name);
}

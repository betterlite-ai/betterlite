use betterlite_config::sections::settings::JsonValue;
use betterlite_server::alerting::spend_report_jobs::{
    MONTHLY_SPEND_REPORT_JOB_ID, SpendJobSchedule, USER_SPEND_ALERTS_JOB_ID,
    WEEKLY_SPEND_REPORT_JOB_ID,
};
use chrono::TimeDelta;

use crate::background_jobs::error::BackgroundJobError;
use crate::scheduled_job_stagger::{FALLBACK_STATS_JOB_ID, NextRunTime, Trigger as _};

use super::support::{assert_before, harness, harness_with, origin, period, register, registered};

#[tokio::test(start_paused = true)]
async fn slack_alerting_is_skipped_without_the_configuration() {
    let mut harness = harness();
    harness.environment.insert(
        "PROMETHEUS_URL".to_owned(),
        "http://prometheus:9090".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    assert!(harness.spawner.jobs().is_empty());
    assert_eq!(
        None,
        harness.events.position("spawn:weekly_spend_report_job")
    );
    assert!(scheduler.inner.get_job(FALLBACK_STATS_JOB_ID).is_none());
}

#[tokio::test(start_paused = true)]
async fn slack_alerting_spawns_the_three_reports_in_order() {
    let mut harness = harness();
    harness.slack_enabled = true;
    let _scheduler = registered(&harness, 0).await;
    let jobs = harness.spawner.jobs();
    assert_eq!(3, jobs.len());
    assert_eq!(WEEKLY_SPEND_REPORT_JOB_ID, jobs[0].id);
    assert_eq!(SpendJobSchedule::EveryDays(7), jobs[0].schedule);
    assert_eq!(601_200, jobs[0].lock_ttl_seconds);
    assert_eq!(Some(10), jobs[0].first_run_delay_seconds);
    assert_eq!(MONTHLY_SPEND_REPORT_JOB_ID, jobs[1].id);
    assert_eq!(SpendJobSchedule::MonthlyOnFirstDay, jobs[1].schedule);
    assert_eq!(3_600, jobs[1].lock_ttl_seconds);
    assert_eq!(None, jobs[1].first_run_delay_seconds);
    assert_eq!(USER_SPEND_ALERTS_JOB_ID, jobs[2].id);
    assert_eq!(SpendJobSchedule::EverySeconds(3_600), jobs[2].schedule);
    assert_eq!(3_540, jobs[2].lock_ttl_seconds);
    assert_eq!(Some(10), jobs[2].first_run_delay_seconds);
    assert_before(
        &harness.events,
        "spawn:weekly_spend_report_job",
        "spawn:monthly_spend_report_job",
    );
    assert_before(
        &harness.events,
        "spawn:monthly_spend_report_job",
        "spawn:user_spend_alerts_job",
    );
}

#[tokio::test(start_paused = true)]
async fn the_configured_frequency_sets_the_weekly_schedule() {
    let mut harness = harness_with(&[("spend_report_frequency", JsonValue::from("3d"))]);
    harness.slack_enabled = true;
    let _scheduler = registered(&harness, 0).await;
    let jobs = harness.spawner.jobs();
    assert_eq!(SpendJobSchedule::EveryDays(3), jobs[0].schedule);
    assert_eq!(255_600, jobs[0].lock_ttl_seconds);
}

#[tokio::test(start_paused = true)]
async fn the_first_runs_take_a_random_jitter() {
    let mut harness = harness();
    harness.slack_enabled = true;
    let _scheduler = registered(&harness, u64::MAX).await;
    let jobs = harness.spawner.jobs();
    assert_eq!(Some(310), jobs[0].first_run_delay_seconds);
    assert_eq!(Some(70), jobs[2].first_run_delay_seconds);
}

#[tokio::test(start_paused = true)]
async fn an_unusable_frequency_stops_registration_before_any_spawn() {
    let mut harness = harness_with(&[("spend_report_frequency", JsonValue::from("0d"))]);
    harness.slack_enabled = true;
    let (_, outcome) = register(&harness, 0).await;
    let Some(BackgroundJobError::SpendReportFrequency(_)) = outcome.err() else {
        panic!("expected a spend report frequency error");
    };
    assert!(harness.spawner.jobs().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_wrong_typed_frequency_names_the_key() {
    let mut harness = harness_with(&[("spend_report_frequency", JsonValue::from(7_i32))]);
    harness.slack_enabled = true;
    let (_, outcome) = register(&harness, 0).await;
    let Some(BackgroundJobError::InvalidSetting { name }) = outcome.err() else {
        panic!("expected an invalid setting error");
    };
    assert_eq!("spend_report_frequency", name);
}

#[tokio::test(start_paused = true)]
async fn a_prometheus_url_registers_the_fallback_stats_job_and_runs_it_once() {
    let mut harness = harness();
    harness.slack_enabled = true;
    harness.environment.insert(
        "PROMETHEUS_URL".to_owned(),
        "http://prometheus:9090".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    let spec = &scheduler.specs[FALLBACK_STATS_JOB_ID];
    assert!(spec.replace_existing);
    assert_eq!(NextRunTime::Unset, spec.next_run_time);
    assert_eq!(None, spec.misfire_grace_seconds);
    assert_eq!(None, period(&scheduler, FALLBACK_STATS_JOB_ID));
    assert_before(
        &harness.events,
        "factory:fallback_stats",
        "insert:prometheus_fallback_stats_job",
    );
    assert_before(
        &harness.events,
        "insert:prometheus_fallback_stats_job",
        "run:fallback_stats",
    );
}

#[tokio::test(start_paused = true)]
async fn an_empty_prometheus_url_registers_no_fallback_stats_job() {
    let mut harness = harness();
    harness.slack_enabled = true;
    harness
        .environment
        .insert("PROMETHEUS_URL".to_owned(), String::new());
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(FALLBACK_STATS_JOB_ID).is_none());
}

#[tokio::test(start_paused = true)]
async fn the_fallback_stats_hour_comes_from_the_environment() {
    let mut harness = harness();
    harness.slack_enabled = true;
    harness.stagger.enabled = false;
    harness.environment.insert(
        "PROMETHEUS_URL".to_owned(),
        "http://prometheus:9090".to_owned(),
    );
    harness.environment.insert(
        "PROMETHEUS_FALLBACK_STATS_SEND_TIME_HOURS".to_owned(),
        "23".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    let trigger = scheduler
        .inner
        .get_job(FALLBACK_STATS_JOB_ID)
        .unwrap()
        .trigger;
    // 2026-05-31T23:00 America/Los_Angeles, six hours after origin at 17:00 local.
    let first = origin()
        .checked_add_signed(TimeDelta::seconds(21_600))
        .unwrap();
    assert_eq!(Some(first), trigger.next_fire_time(None, origin()));
    // 2026-06-01T23:00 America/Los_Angeles, the next daily slot.
    let second = origin()
        .checked_add_signed(TimeDelta::seconds(108_000))
        .unwrap();
    assert_eq!(Some(second), trigger.next_fire_time(Some(first), first));
}

#[tokio::test(start_paused = true)]
async fn an_unusable_fallback_stats_hour_stops_registration() {
    let mut harness = harness();
    harness.slack_enabled = true;
    harness.environment.insert(
        "PROMETHEUS_URL".to_owned(),
        "http://prometheus:9090".to_owned(),
    );
    harness.environment.insert(
        "PROMETHEUS_FALLBACK_STATS_SEND_TIME_HOURS".to_owned(),
        "200".to_owned(),
    );
    let (_, outcome) = register(&harness, 0).await;
    let Some(BackgroundJobError::InvalidValue { name, value }) = outcome.err() else {
        panic!("expected an invalid value error");
    };
    assert_eq!("PROMETHEUS_FALLBACK_STATS_SEND_TIME_HOURS", name);
    assert_eq!("200", value);
}
